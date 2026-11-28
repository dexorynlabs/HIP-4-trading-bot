//! Event-driven strategy loop.
//!
//! The loop wakes on:
//! - every top-of-book change (no polling delay),
//! - the end of a cooldown (so a signal that appeared during it is acted on at once),
//! - a 500 ms clock tick (time-based exits, expiry),
//! - a fresh position snapshot from the background [`PositionPoller`].
//!
//! The only network I/O on this loop is the order itself. Position
//! reconciliation runs in its own task, so a slow `/info` call can never
//! delay a stop-loss. While an order is in flight, newer books are coalesced
//! by the `watch` channel, so the next decision always uses the freshest book.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep_until, MissedTickBehavior};
use tracing::{error, info, warn};

use crate::execution::Executor;
use crate::strategy::{Ctx, Strategy};
use crate::types::{OrderStatus, Report, Side};
use crate::util::{fmt_duration_ms, now_ms};
use crate::venue::feed::Feed;
use crate::venue::info::InfoClient;

/// Granularity of time-based decisions (pre-expiry exit, expiry detection).
const CLOCK_TICK: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub cooldown_ms: u64,
    pub position_refresh_ms: u64,
    pub feed_stale_ms: u64,
    /// Leave the market this long after its expiry.
    pub expiry_grace_ms: u64,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Shutdown,
    Halted,
    Expired,
}

pub struct Engine<'a> {
    pub exec: &'a mut Executor,
    pub info: &'a InfoClient,
    /// Account to reconcile positions against (None = simulated only).
    pub account: Option<&'a str>,
    pub feed: &'a mut Feed,
    pub strategy: &'a mut dyn Strategy,
    pub cfg: &'a EngineConfig,
}

impl Engine<'_> {
    pub async fn run(self, mut position: f64) -> Result<Exit> {
        let Engine { exec, info, account, feed, strategy, cfg } = self;
        let started = Instant::now();

        // Live only: dry runs keep their simulated position.
        let mut poller = match (cfg.dry_run, account) {
            (false, Some(acc)) => Some(PositionPoller::spawn(
                info.clone(),
                acc.to_string(),
                exec.instrument().token.clone(),
                Duration::from_millis(cfg.position_refresh_ms),
            )),
            _ => None,
        };
        let mut clock = interval(CLOCK_TICK);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut cooldown_until = Instant::now();
        // Snapshots requested before this are older than our own fill accounting.
        let mut last_order_at = started;
        // Set after a rejected / unanswered order: no new orders until a
        // position snapshot requested after this instant confirms the holding.
        let mut sync_after: Option<Instant> = None;
        let mut stale_warned = false;

        let shutdown = tokio::signal::ctrl_c();
        tokio::pin!(shutdown);

        info!(
            strategy = strategy.name(),
            coin = %exec.instrument().coin,
            position,
            dry_run = cfg.dry_run,
            "strategy loop started (Ctrl+C to stop)"
        );

        loop {
            let cooling = Instant::now() < cooldown_until;
            tokio::select! {
                biased;
                _ = &mut shutdown => { info!("shutdown requested"); return Ok(Exit::Shutdown); }
                changed = feed.rx.changed() => {
                    if changed.is_err() { bail!("market feed task ended"); }
                }
                _ = sleep_until(cooldown_until.into()), if cooling => {}
                snap = next_snapshot(&mut poller) => match snap {
                    Some(s) if s.requested_at >= last_order_at => {
                        if (s.shares - position).abs() > 1e-9 {
                            info!(old = position, new = s.shares, "position reconciled");
                        }
                        position = s.shares;
                        if sync_after.is_some_and(|t| s.requested_at >= t) {
                            info!(position, "position confirmed; trading resumes");
                            sync_after = None;
                        }
                    }
                    // Taken before our last order: local accounting is newer.
                    Some(_) => {}
                    None => { warn!("position poller stopped"); poller = None; }
                },
                _ = clock.tick() => {
                    if let Some(ttl) = exec.instrument().time_to_expiry_ms(now_ms()) {
                        if ttl < -(cfg.expiry_grace_ms as i64) {
                            info!(coin = %exec.instrument().coin, position, "market expired; settlement is automatic");
                            return Ok(Exit::Expired);
                        }
                    }
                }
            }

            if exec.risk().halted() {
                error!("risk circuit breaker tripped; stopping");
                return Ok(Exit::Halted);
            }
            if Instant::now() < cooldown_until || sync_after.is_some() {
                continue;
            }
            let Some(book) = *feed.rx.borrow_and_update() else { continue };
            if feed.is_stale(cfg.feed_stale_ms) {
                if !stale_warned {
                    warn!(max_ms = cfg.feed_stale_ms, "market feed stale; not trading");
                    stale_warned = true;
                }
                continue;
            }
            stale_warned = false;

            let ctx = Ctx { book: &book, position, instrument: exec.instrument(), now_ms: now_ms() };
            let Some(intent) = strategy.on_book(&ctx) else { continue };

            // Hot path: nothing is logged until the order has been answered.
            let result = exec.execute(&intent, Some(&book), Some(position)).await;
            last_order_at = Instant::now();
            cooldown_until = last_order_at + Duration::from_millis(cfg.cooldown_ms);

            match result {
                Ok(report) => {
                    info!(reason = intent.reason, %book, "signal");
                    log_report(&report);
                    let filled = report.filled_shares();
                    position = match report.side {
                        Side::Buy => position + filled,
                        Side::Sell => (position - filled).max(0.0),
                    };
                    if let (Some(p), OrderStatus::Rejected(_) | OrderStatus::Unknown(_)) = (&poller, &report.status) {
                        warn!("order outcome not confirmed; pausing until the exchange position is re-read");
                        sync_after = Some(last_order_at);
                        p.refresh_now();
                    }
                    strategy.on_report(&report);
                }
                // Err = nothing was sent (price guard, risk limit, size rounds to 0).
                Err(e) => warn!(error = %format_args!("{e:#}"), reason = intent.reason, %book, "order not placed"),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Background position reconciliation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Snapshot {
    shares: f64,
    /// When the request left, so the engine can drop answers that predate its own fills.
    requested_at: Instant,
}

/// Polls the exchange balance of one token off the hot path.
struct PositionPoller {
    rx: watch::Receiver<Option<Snapshot>>,
    kick: Arc<Notify>,
    task: JoinHandle<()>,
}

impl PositionPoller {
    fn spawn(info: InfoClient, account: String, token: String, every: Duration) -> Self {
        let (tx, rx) = watch::channel(None);
        let kick = Arc::new(Notify::new());
        let wake = kick.clone();
        let task = tokio::spawn(async move {
            let mut tick = interval(every);
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = wake.notified() => {}
                }
                let requested_at = Instant::now();
                match info.balance_of(&account, &token).await {
                    Ok(shares) => {
                        if tx.send(Some(Snapshot { shares, requested_at })).is_err() {
                            return;
                        }
                    }
                    Err(e) => warn!(error = %format_args!("{e:#}"), "position refresh failed"),
                }
            }
        });
        Self { rx, kick, task }
    }

    /// Request an immediate refresh (e.g. after an unanswered order).
    fn refresh_now(&self) {
        self.kick.notify_one();
    }
}

impl Drop for PositionPoller {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Next snapshot; pends forever when there is no poller (dry run).
/// `None` = the poller task ended.
async fn next_snapshot(poller: &mut Option<PositionPoller>) -> Option<Snapshot> {
    match poller {
        Some(p) => {
            p.rx.changed().await.ok()?;
            *p.rx.borrow_and_update()
        }
        None => std::future::pending().await,
    }
}

// ---------------------------------------------------------------------------
// Logging helpers
// ---------------------------------------------------------------------------

pub fn log_report(r: &Report) {
    let status = match &r.status {
        OrderStatus::Filled { shares, avg_px, oid } => format!("FILLED {shares} @ {avg_px} (oid {oid})"),
        OrderStatus::Resting { oid } => format!("RESTING (oid {oid})"),
        OrderStatus::NoFill(m) => format!("NO FILL: {m}"),
        OrderStatus::Rejected(m) => format!("REJECTED: {m}"),
        OrderStatus::Unknown(m) => format!("UNKNOWN (no answer, may have executed): {m}"),
        OrderStatus::Simulated { shares, px } => format!("SIMULATED fill {shares} @ {px}"),
    };
    if matches!(r.status, OrderStatus::Rejected(_) | OrderStatus::Unknown(_)) {
        warn!(side = %r.side, reason = r.reason, px = r.limit_px, shares = r.shares, tif = ?r.tif, cloid = %r.cloid, latency = %r.timings, "ORDER {status}");
    } else {
        info!(side = %r.side, reason = r.reason, px = r.limit_px, shares = r.shares, tif = ?r.tif, cloid = %r.cloid, latency = %r.timings, "ORDER {status}");
    }
}

pub fn ttl_str(ttl_ms: Option<i64>) -> String {
    ttl_ms.map(fmt_duration_ms).unwrap_or_else(|| "-".into())
}
