//! HIP-4 outcome-market trading bot (Hyperliquid / outcome.xyz).
//!
//! Layers (top -> bottom):
//!   main      wiring + modes
//!   engine    event loop (book change -> strategy -> executor)
//!   strategy  decides *what* (Intent)
//!   execution decides *how* (price, size, risk, sign, send)
//!   risk      pre-trade limits + circuit breaker
//!   venue     Hyperliquid: info, exchange, ws feed/post, wire formats
//!   signing   L1 action EIP-712 signing

mod config;
mod engine;
mod execution;
mod risk;
mod signing;
mod strategy;
mod types;
mod util;
mod venue;

use std::process::ExitCode;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use config::{CancelScope, Config, Mode};
use engine::{log_report, ttl_str, Engine, EngineConfig, Exit};
use execution::{ExecConfig, Executor};
use risk::RiskManager;
use signing::{parse_address, Signer};
use strategy::threshold::Threshold;
use strategy::Strategy;
use types::Side;
use util::now_ms;
use venue::exchange::{ExchangeClient, Transport};
use venue::feed::Feed;
use venue::info::InfoClient;
use venue::meta::Instrument;
use venue::wire::BuilderWire;
use venue::ws::WsPoster;

/// Well-known SDK test key. Only used to sign in DRY_RUN when no key is set.
const DRY_RUN_KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";

#[tokio::main]
async fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let _log_guard = init_logging(); // flushes buffered log lines on exit
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Log lines are handed to a background writer thread, so a slow terminal,
/// file or journald never blocks the trading loop.
fn init_logging() -> tracing_appender::non_blocking::WorkerGuard {
    let (writer, guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .lossy(false)
        .finish(std::io::stdout());
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,hip4_bot=debug"));
    let json = std::env::var("LOG_JSON").is_ok_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter).with_target(false).with_writer(writer);
    if json {
        builder.json().init();
    } else {
        builder.init();
    }
    guard
}

async fn run() -> Result<()> {
    let cfg = Config::from_env()?;
    info!(
        mode = ?cfg.mode,
        dry_run = cfg.dry_run,
        network = if cfg.network.mainnet { "mainnet" } else { "testnet" },
        api = %cfg.network.api_url,
        "hip4-bot starting"
    );
    let http = venue::http_client(cfg.network.http_timeout_ms)?;
    let info = InfoClient::new(http.clone(), &cfg.network.api_url);

    match cfg.mode {
        Mode::Markets => markets(&cfg, &info).await,
        Mode::Account => account(&cfg, &info).await,
        Mode::Watch => watch(&cfg, &info).await,
        Mode::Buy => one_shot(&cfg, &info, http, Side::Buy).await,
        Mode::Sell => one_shot(&cfg, &info, http, Side::Sell).await,
        Mode::Cancel => cancel(&cfg, &info, http).await,
        Mode::Strategy => run_strategy(&cfg, &info, http).await,
    }
}

// ---------------------------------------------------------------------------
// Wiring helpers
// ---------------------------------------------------------------------------

/// Real key if configured; in DRY_RUN fall back to a throwaway test key.
fn signer(cfg: &Config) -> Result<(Signer, bool)> {
    match &cfg.account.private_key {
        Some(k) => Ok((Signer::from_hex(k, cfg.network.mainnet)?, true)),
        None if cfg.dry_run => {
            warn!("HL_PRIVATE_KEY not set: DRY_RUN signs with a throwaway test key");
            Ok((Signer::from_hex(DRY_RUN_KEY, cfg.network.mainnet)?, false))
        }
        None => bail!("HL_PRIVATE_KEY is required"),
    }
}

/// Address for balance/order queries: vault > HL_ACCOUNT_ADDRESS > signer (real keys only).
fn query_address(cfg: &Config, signer: Option<(&Signer, bool)>) -> Option<String> {
    let real_signer = signer.and_then(|(s, real)| real.then(|| s.address()));
    if cfg.account.account_address.is_none() && cfg.account.vault_address.is_none() && real_signer.is_some() {
        warn!("HL_ACCOUNT_ADDRESS not set: assuming HL_PRIVATE_KEY is the main wallet (not an API wallet)");
    }
    cfg.query_address(real_signer)
}

async fn resolve_instrument(cfg: &Config, info: &InfoClient) -> Result<Instrument> {
    let meta = info.outcome_meta().await.context("fetch outcomeMeta")?;
    let now = now_ms();
    let spec = cfg.market.select(&meta, now)?;
    let inst = Instrument::from_spec(spec, cfg.outcome_side);
    info!(
        outcome = inst.outcome,
        side = %inst.side_name,
        coin = %inst.coin,
        asset = inst.asset,
        expires_in = %ttl_str(inst.time_to_expiry_ms(now)),
        quote = %inst.quote_token,
        market = %spec.summary(now),
        "market selected"
    );
    Ok(inst)
}

async fn build_executor(cfg: &Config, http: reqwest::Client, signer: Signer, inst: Instrument) -> Result<Executor> {
    let vault = match &cfg.account.vault_address {
        Some(v) => Some((parse_address(v)?, v.clone())),
        None => None,
    };
    let ws = match (cfg.transport.order_transport, cfg.dry_run) {
        (Transport::Ws, false) => {
            let poster = WsPoster::spawn(cfg.network.ws_url.clone(), Duration::from_millis(cfg.transport.ws_ping_ms));
            if !poster.wait_connected(Duration::from_secs(5)).await {
                warn!("order websocket not connected yet; orders will use HTTP until it is");
            }
            Some(poster)
        }
        _ => None,
    };
    let exch = ExchangeClient::new(
        http,
        &cfg.network.api_url,
        signer,
        vault,
        cfg.transport.expires_after_ms,
        ws,
        Duration::from_millis(cfg.transport.ws_post_timeout_ms),
    );
    info!(signer = exch.signer_address(), transport = ?cfg.transport.order_transport, "executor ready");
    let builder = cfg.order.builder_address.as_ref().map(|b| BuilderWire { b: b.clone(), f: cfg.order.builder_fee_tenths_bp });
    Ok(Executor::new(
        exch,
        RiskManager::new(cfg.risk.clone()),
        inst,
        ExecConfig { sz_decimals: cfg.order.sz_decimals, price_tick: cfg.order.price_tick, builder, dry_run: cfg.dry_run },
    ))
}

// ---------------------------------------------------------------------------
// Modes
// ---------------------------------------------------------------------------

async fn markets(cfg: &Config, info: &InfoClient) -> Result<()> {
    let meta = info.outcome_meta().await?;
    let now = now_ms();
    let list = match cfg.market.outcome_id {
        Some(id) => meta.outcomes.iter().filter(|o| o.outcome == id).collect(),
        None => cfg.market.candidates(&meta, now),
    };
    info!(live = meta.outcomes.len(), matching = list.len(), questions = meta.questions.len(), "outcomeMeta");
    for o in list.iter().take(cfg.markets_list_limit) {
        println!("{}", o.summary(now));
    }
    if list.len() > cfg.markets_list_limit {
        println!("... {} more (raise MARKETS_LIST_LIMIT or narrow the filters)", list.len() - cfg.markets_list_limit);
    }
    for q in meta.questions.iter().take(cfg.markets_list_limit) {
        println!(
            "question={:<5} {} | outcomes={:?} fallback={:?} settled={:?}",
            q.question, q.name, q.named_outcomes, q.fallback_outcome, q.settled_named_outcomes
        );
    }
    Ok(())
}

async fn account(cfg: &Config, info: &InfoClient) -> Result<()> {
    let signer = cfg.account.private_key.as_ref().map(|k| Signer::from_hex(k, cfg.network.mainnet)).transpose()?;
    if let Some(s) = &signer {
        info!(signer = s.address(), "signing key");
    }
    let addr = query_address(cfg, signer.as_ref().map(|s| (s, true))).context("set HL_ACCOUNT_ADDRESS (or HL_PRIVATE_KEY)")?;
    let balances = info.spot_balances(&addr).await?;
    println!("account {addr}");
    for b in balances.iter().filter(|b| b.total() != 0.0) {
        println!("  {:<10} total={:<16} available={}", b.coin, b.total, b.available());
    }
    let orders = info.open_orders(&addr).await?;
    println!("open orders: {}", orders.len());
    for o in &orders {
        println!("  {:<10} {} {} @ {} oid={} cloid={}", o.coin, if o.side == "B" { "BUY " } else { "SELL" }, o.sz, o.limit_px, o.oid, o.cloid.as_deref().unwrap_or("-"));
    }
    Ok(())
}

async fn watch(cfg: &Config, info: &InfoClient) -> Result<()> {
    let inst = resolve_instrument(cfg, info).await?;
    let mut feed = Feed::spawn(cfg.network.ws_url.clone(), inst.coin.clone(), cfg.transport.feed_channel, Duration::from_millis(cfg.transport.ws_ping_ms));
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            r = feed.rx.changed() => if r.is_err() { bail!("feed ended") },
        }
        let Some(b) = *feed.rx.borrow_and_update() else {
            warn!("feed disconnected");
            continue;
        };
        // exchange -> local delivery delay (includes clock skew; keep NTP synced).
        let lag_ms = now_ms() as i64 - b.exch_time_ms as i64;
        info!(
            coin = %inst.coin,
            %b,
            spread = b.spread().map(|s| format!("{s:.5}")).unwrap_or_else(|| "-".into()),
            lag_ms,
            expires_in = %ttl_str(inst.time_to_expiry_ms(now_ms())),
            "book"
        );
    }
}

async fn one_shot(cfg: &Config, info: &InfoClient, http: reqwest::Client, side: Side) -> Result<()> {
    let (signer, real) = signer(cfg)?;
    let addr = query_address(cfg, Some((&signer, real)));
    let inst = resolve_instrument(cfg, info).await?;

    let position = match &addr {
        Some(a) => Some(info.balance_of(a, &inst.token).await?),
        None => None,
    };
    let intent = cfg.one_shot_intent(side);
    // Market orders need a book; dry runs use it to simulate the fill.
    let needs_book = matches!(intent.price, types::PriceSpec::Market { .. }) || cfg.dry_run;
    let book = if needs_book { Some(info.l2_book(&inst.coin).await?) } else { None };
    if let Some(b) = &book {
        info!(coin = %inst.coin, %b, "book snapshot");
    }
    info!(position = ?position, intent = ?intent, "submitting");

    let token = inst.token.clone();
    let mut exec = build_executor(cfg, http, signer, inst).await?;
    let report = exec.execute(&intent, book.as_ref(), position).await?;
    log_report(&report);
    if let (Some(a), false) = (&addr, cfg.dry_run) {
        info!(position = info.balance_of(a, &token).await.unwrap_or(f64::NAN), "position after order");
    }
    Ok(())
}

async fn cancel(cfg: &Config, info: &InfoClient, http: reqwest::Client) -> Result<()> {
    let (signer, real) = signer(cfg)?;
    let addr = query_address(cfg, Some((&signer, real))).context("set HL_ACCOUNT_ADDRESS to list open orders")?;
    let coin = match cfg.order.cancel_scope {
        CancelScope::Market => Some(resolve_instrument(cfg, info).await?.coin),
        CancelScope::AllOutcomes => None,
    };
    let orders: Vec<(String, u64)> = info
        .open_orders(&addr)
        .await?
        .into_iter()
        .filter(|o| o.coin.starts_with('#') && coin.as_ref().is_none_or(|c| &o.coin == c))
        .map(|o| (o.coin, o.oid))
        .collect();
    if orders.is_empty() {
        info!("no open outcome orders to cancel");
        return Ok(());
    }
    let exec = build_executor(cfg, http, signer, Instrument::new(0, cfg.outcome_side)).await?;
    let (ok, errors) = exec.cancel(&orders).await?;
    info!(cancelled = ok, failed = errors.len(), "cancel done");
    for e in errors {
        warn!(error = %e, "cancel failed");
    }
    Ok(())
}

fn build_strategy(cfg: &Config) -> Box<dyn Strategy> {
    Box::new(Threshold::new(cfg.strategy.params.clone()))
}

async fn run_strategy(cfg: &Config, info: &InfoClient, http: reqwest::Client) -> Result<()> {
    let (signer, real) = signer(cfg)?;
    let addr = query_address(cfg, Some((&signer, real)));
    if !cfg.dry_run && addr.is_none() {
        bail!("live strategy needs HL_ACCOUNT_ADDRESS (or a main-wallet HL_PRIVATE_KEY) for position tracking");
    }
    let mut strategy = build_strategy(cfg);
    let ecfg = EngineConfig {
        cooldown_ms: cfg.strategy.cooldown_ms,
        position_refresh_ms: cfg.strategy.position_refresh_ms,
        feed_stale_ms: cfg.transport.feed_stale_ms,
        expiry_grace_ms: 5_000,
        dry_run: cfg.dry_run,
    };

    let mut exec: Option<Executor> = None;
    let mut signer = Some(signer);
    loop {
        let inst = match resolve_instrument(cfg, info).await {
            Ok(i) => i,
            Err(e) if cfg.auto_roll && exec.is_some() => {
                warn!(error = %format_args!("{e:#}"), "no next market yet; retrying in 15s");
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(15)) => continue,
                }
            }
            Err(e) => return Err(e),
        };

        match exec.as_mut() {
            Some(x) => x.set_instrument(inst.clone()),
            None => exec = Some(build_executor(cfg, http.clone(), signer.take().expect("signer"), inst.clone()).await?),
        }
        let exec = exec.as_mut().expect("executor initialised");
        strategy.on_new_market(&inst);

        let mut feed = Feed::spawn(cfg.network.ws_url.clone(), inst.coin.clone(), cfg.transport.feed_channel, Duration::from_millis(cfg.transport.ws_ping_ms));
        match feed.first_book(Duration::from_secs(10)).await {
            Some(b) => info!(coin = %inst.coin, %b, "first book"),
            None => warn!(coin = %inst.coin, "no book within 10s (empty market?); waiting for updates"),
        }
        let position = match &addr {
            Some(a) if !cfg.dry_run => info.balance_of(a, &inst.token).await?,
            _ => 0.0,
        };

        let exit = Engine { exec, info, account: addr.as_deref(), feed: &mut feed, strategy: strategy.as_mut(), cfg: &ecfg }.run(position).await?;
        match exit {
            Exit::Shutdown => return Ok(()),
            Exit::Halted => bail!("halted by risk circuit breaker (MAX_CONSECUTIVE_FAILURES)"),
            Exit::Expired if cfg.auto_roll && cfg.market.outcome_id.is_none() => {
                info!("rolling to the next market instance");
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            Exit::Expired => return Ok(()),
        }
    }
}
