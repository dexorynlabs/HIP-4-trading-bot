//! Typed `.env` configuration. Parsed and validated once at startup; the
//! hot path never reads the environment.

use std::env;
use std::fmt::Display;
use std::str::FromStr;

use anyhow::{bail, ensure, Context, Error, Result};

use crate::risk::RiskLimits;
use crate::strategy::threshold::ThresholdParams;
use crate::types::{Intent, OutcomeSide, PriceSpec, Side, SizeSpec, Tif};
use crate::venue::exchange::Transport;
use crate::venue::feed::FeedChannel;
use crate::venue::meta::MarketFilter;
use crate::venue::{MAINNET_API, MAINNET_WS, TESTNET_API, TESTNET_WS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// List live outcome markets.
    Markets,
    /// Stream top of book for the selected market.
    Watch,
    /// Balances and open orders.
    Account,
    /// One-shot buy.
    Buy,
    /// One-shot sell.
    Sell,
    /// Cancel open orders.
    Cancel,
    /// Run the strategy loop.
    Strategy,
}

impl FromStr for Mode {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "markets" => Self::Markets,
            "watch" | "book" => Self::Watch,
            "account" | "balances" => Self::Account,
            "buy" => Self::Buy,
            "sell" => Self::Sell,
            "cancel" => Self::Cancel,
            "strategy" | "run" => Self::Strategy,
            other => bail!("invalid BOT_MODE '{other}' (markets|watch|account|buy|sell|cancel|strategy)"),
        })
    }
}

impl Mode {
    pub fn sends_orders(self) -> bool {
        matches!(self, Mode::Buy | Mode::Sell | Mode::Cancel | Mode::Strategy)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderType {
    /// IOC at best price +/- SLIPPAGE.
    Market,
    /// LIMIT_PRICE with TIME_IN_FORCE.
    Limit,
}

impl FromStr for OrderType {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "market" => Ok(Self::Market),
            "limit" => Ok(Self::Limit),
            other => bail!("invalid ORDER_TYPE '{other}' (market|limit)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelScope {
    /// Only the selected market's coin.
    Market,
    /// Every outcome (`#...`) order on the account.
    AllOutcomes,
}

impl FromStr for CancelScope {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "market" => Ok(Self::Market),
            "all" => Ok(Self::AllOutcomes),
            other => bail!("invalid CANCEL_SCOPE '{other}' (market|all)"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NetworkConfig {
    pub mainnet: bool,
    pub api_url: String,
    pub ws_url: String,
    pub http_timeout_ms: u64,
}

#[derive(Clone)]
pub struct AccountConfig {
    /// Signing key: API/agent wallet (recommended) or main wallet.
    pub private_key: Option<String>,
    /// Account whose balances/orders are used (master or sub-account).
    pub account_address: Option<String>,
    /// Trade on behalf of a vault / sub-account.
    pub vault_address: Option<String>,
}

impl std::fmt::Debug for AccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountConfig")
            .field("private_key", &self.private_key.as_ref().map(|_| "<redacted>"))
            .field("account_address", &self.account_address)
            .field("vault_address", &self.vault_address)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct OrderConfig {
    pub order_type: OrderType,
    pub order_size_usd: f64,
    pub order_shares: Option<f64>,
    pub sell_shares: Option<f64>, // None = all
    pub limit_price: f64,
    pub tif: Tif,
    pub slippage: f64,
    pub sz_decimals: u32,
    pub price_tick: f64,
    pub builder_address: Option<String>,
    pub builder_fee_tenths_bp: u64,
    pub cancel_scope: CancelScope,
}

#[derive(Debug, Clone)]
pub struct TransportConfig {
    pub order_transport: Transport,
    pub ws_post_timeout_ms: u64,
    pub expires_after_ms: u64,
    pub feed_channel: FeedChannel,
    pub ws_ping_ms: u64,
    pub feed_stale_ms: u64,
}

#[derive(Debug, Clone)]
pub struct StrategyConfig {
    pub params: ThresholdParams,
    pub cooldown_ms: u64,
    pub position_refresh_ms: u64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub mode: Mode,
    pub dry_run: bool,
    pub network: NetworkConfig,
    pub account: AccountConfig,
    pub market: MarketFilter,
    pub outcome_side: OutcomeSide,
    pub auto_roll: bool,
    pub markets_list_limit: usize,
    pub order: OrderConfig,
    pub transport: TransportConfig,
    pub strategy: StrategyConfig,
    pub risk: RiskLimits,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let mode: Mode = parse("BOT_MODE", Mode::Markets)?;
        let dry_run = parse("DRY_RUN", true)?;

        let mainnet = match var("HL_NETWORK").as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("mainnet") => true,
            Some("testnet") => false,
            Some(other) => bail!("invalid HL_NETWORK '{other}' (mainnet|testnet)"),
        };
        let network = NetworkConfig {
            mainnet,
            api_url: var("HL_API_URL").unwrap_or_else(|| (if mainnet { MAINNET_API } else { TESTNET_API }).into()),
            ws_url: var("HL_WS_URL").unwrap_or_else(|| (if mainnet { MAINNET_WS } else { TESTNET_WS }).into()),
            http_timeout_ms: parse("HTTP_TIMEOUT_MS", 3000)?,
        };

        let account = AccountConfig {
            private_key: var("HL_PRIVATE_KEY"),
            account_address: var("HL_ACCOUNT_ADDRESS").map(|a| a.to_ascii_lowercase()),
            vault_address: var("HL_VAULT_ADDRESS").map(|a| a.to_ascii_lowercase()),
        };

        let market = MarketFilter {
            outcome_id: parse_opt("OUTCOME_ID")?,
            class: var("MARKET_CLASS"),
            underlying: var("MARKET_UNDERLYING"),
            period: var("MARKET_PERIOD"),
            venue: var("MARKET_VENUE"),
            search: var("MARKET_SEARCH"),
            min_time_to_expiry_ms: parse::<u64>("MIN_TIME_TO_EXPIRY_SECS", 60)? * 1000,
        };

        let order = OrderConfig {
            order_type: parse("ORDER_TYPE", OrderType::Market)?,
            order_size_usd: parse("ORDER_SIZE_USD", 12.0)?,
            order_shares: parse_opt("ORDER_SHARES")?,
            sell_shares: match var("SELL_SHARES").as_deref().map(str::to_ascii_lowercase).as_deref() {
                None | Some("all") => None,
                Some(n) => Some(n.parse().with_context(|| format!("SELL_SHARES='{n}' must be 'all' or a number"))?),
            },
            limit_price: parse("LIMIT_PRICE", 0.50)?,
            tif: parse("TIME_IN_FORCE", Tif::Gtc)?,
            slippage: parse("SLIPPAGE", 0.02)?,
            sz_decimals: parse("SZ_DECIMALS", 0)?,
            price_tick: parse("PRICE_TICK", 0.0)?,
            builder_address: var("BUILDER_ADDRESS").map(|a| a.to_ascii_lowercase()),
            builder_fee_tenths_bp: parse("BUILDER_FEE_TENTHS_BP", 0)?,
            cancel_scope: parse("CANCEL_SCOPE", CancelScope::Market)?,
        };

        let transport = TransportConfig {
            order_transport: match var("ORDER_TRANSPORT").as_deref().map(str::to_ascii_lowercase).as_deref() {
                None | Some("ws") => Transport::Ws,
                Some("http") => Transport::Http,
                Some(other) => bail!("invalid ORDER_TRANSPORT '{other}' (ws|http)"),
            },
            ws_post_timeout_ms: parse("WS_POST_TIMEOUT_MS", 2000)?,
            expires_after_ms: parse("ORDER_EXPIRES_AFTER_MS", 0)?,
            feed_channel: parse("FEED_CHANNEL", FeedChannel::Bbo)?,
            ws_ping_ms: parse("WS_PING_INTERVAL_MS", 15_000)?,
            feed_stale_ms: parse("FEED_STALE_MS", 45_000)?,
        };

        let strategy = StrategyConfig {
            params: ThresholdParams {
                entry_price: parse("ENTRY_PRICE", 0.40)?,
                take_profit_price: parse("TAKE_PROFIT_PRICE", 0.60)?,
                stop_loss_price: parse("STOP_LOSS_PRICE", 0.25)?,
                order_usd: order.order_size_usd,
                slippage: order.slippage,
                min_position_shares: parse("MIN_POSITION_SHARES", 1.0)?,
                exit_before_expiry_ms: parse::<u64>("EXIT_BEFORE_EXPIRY_SECS", 0)? * 1000,
                min_entry_ttl_ms: parse::<u64>("MIN_ENTRY_TIME_TO_EXPIRY_SECS", 300)? * 1000,
                max_entries: parse("MAX_ENTRIES_PER_MARKET", 1)?,
            },
            cooldown_ms: parse("COOLDOWN_MS", 1000)?,
            position_refresh_ms: parse("POSITION_REFRESH_MS", 5000)?,
        };

        let risk = RiskLimits {
            max_order_usd: parse("MAX_ORDER_USD", 50.0)?,
            max_position_usd: parse("MAX_POSITION_USD", 200.0)?,
            min_order_usd: parse("MIN_ORDER_USD", 10.0)?,
            max_buy_price: parse("MAX_BUY_PRICE", 0.97)?,
            min_sell_price: parse("MIN_SELL_PRICE", 0.02)?,
            max_trades_per_day: parse("MAX_TRADES_PER_DAY", 100)?,
            max_consecutive_failures: parse("MAX_CONSECUTIVE_FAILURES", 5)?,
        };

        let cfg = Self {
            mode,
            dry_run,
            network,
            account,
            market,
            outcome_side: parse("OUTCOME_SIDE", OutcomeSide::Yes)?,
            auto_roll: parse("AUTO_ROLL", true)?,
            markets_list_limit: parse("MARKETS_LIST_LIMIT", 50)?,
            order,
            transport,
            strategy,
            risk,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let unit = |name: &str, v: f64| -> Result<()> {
            ensure!(v > 0.0 && v < 1.0, "{name}={v} must be strictly between 0 and 1");
            Ok(())
        };
        let r = &self.risk;
        unit("MAX_BUY_PRICE", r.max_buy_price)?;
        unit("MIN_SELL_PRICE", r.min_sell_price)?;
        ensure!(r.min_sell_price < r.max_buy_price, "MIN_SELL_PRICE must be < MAX_BUY_PRICE");
        ensure!(r.max_order_usd >= r.min_order_usd, "MAX_ORDER_USD must be >= MIN_ORDER_USD");
        ensure!(r.max_consecutive_failures > 0, "MAX_CONSECUTIVE_FAILURES must be > 0");

        let o = &self.order;
        ensure!(o.order_size_usd > 0.0, "ORDER_SIZE_USD must be > 0");
        ensure!((0.0..0.5).contains(&o.slippage), "SLIPPAGE={} must be in [0, 0.5) (absolute price units)", o.slippage);
        ensure!(o.sz_decimals <= 8, "SZ_DECIMALS must be <= 8");
        ensure!(o.price_tick >= 0.0 && o.price_tick < 1.0, "PRICE_TICK must be in [0, 1)");
        if o.order_type == OrderType::Limit {
            unit("LIMIT_PRICE", o.limit_price)?;
        }
        if let Some(n) = o.order_shares {
            ensure!(n > 0.0, "ORDER_SHARES must be > 0");
        }
        if let Some(n) = o.sell_shares {
            ensure!(n > 0.0, "SELL_SHARES must be > 0 or 'all'");
        }
        ensure!(o.builder_fee_tenths_bp <= 1000, "BUILDER_FEE_TENTHS_BP max is 1000 (1%)");
        if o.builder_fee_tenths_bp > 0 {
            ensure!(o.builder_address.is_some(), "BUILDER_FEE_TENTHS_BP set but BUILDER_ADDRESS is empty");
        }

        if self.mode == Mode::Strategy {
            let p = &self.strategy.params;
            unit("ENTRY_PRICE", p.entry_price)?;
            if p.take_profit_price > 0.0 {
                unit("TAKE_PROFIT_PRICE", p.take_profit_price)?;
                ensure!(p.take_profit_price > p.entry_price, "TAKE_PROFIT_PRICE must be > ENTRY_PRICE (or 0 to disable)");
            }
            if p.stop_loss_price > 0.0 {
                unit("STOP_LOSS_PRICE", p.stop_loss_price)?;
                ensure!(p.stop_loss_price < p.entry_price, "STOP_LOSS_PRICE must be < ENTRY_PRICE (or 0 to disable)");
            }
            ensure!(self.strategy.position_refresh_ms >= 250, "POSITION_REFRESH_MS must be >= 250");
        }

        ensure!(self.transport.ws_ping_ms >= 1000 && self.transport.ws_ping_ms < 60_000, "WS_PING_INTERVAL_MS must be in [1000, 60000) (server idles out at 60s)");

        if self.mode.sends_orders() && !self.dry_run {
            ensure!(self.account.private_key.is_some(), "HL_PRIVATE_KEY is required when DRY_RUN=false");
        }
        Ok(())
    }

    /// Account whose balances and orders matter (vault > account > signer).
    pub fn query_address(&self, signer_address: Option<&str>) -> Option<String> {
        self.account
            .vault_address
            .clone()
            .or_else(|| self.account.account_address.clone())
            .or_else(|| signer_address.map(str::to_string))
    }

    /// The order a one-shot `buy` / `sell` mode sends.
    pub fn one_shot_intent(&self, side: Side) -> Intent {
        let o = &self.order;
        let size = match side {
            Side::Buy => o.order_shares.map(SizeSpec::Shares).unwrap_or(SizeSpec::Notional(o.order_size_usd)),
            Side::Sell => o.sell_shares.map(SizeSpec::Shares).unwrap_or(SizeSpec::All),
        };
        let price = match o.order_type {
            OrderType::Market => PriceSpec::Market { slippage: o.slippage },
            OrderType::Limit => PriceSpec::Limit { price: o.limit_price, tif: o.tif },
        };
        Intent { side, size, price, reason: "manual" }
    }
}

// ---------------------------------------------------------------------------
// env helpers
// ---------------------------------------------------------------------------

/// Trimmed, non-empty value (inline `# comments` are stripped by dotenvy).
fn var(key: &str) -> Option<String> {
    env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn parse<T: FromStr>(key: &str, default: T) -> Result<T>
where
    T::Err: Display,
{
    match var(key) {
        None => Ok(default),
        Some(v) => v.parse().map_err(|e| anyhow::anyhow!("{key}='{v}': {e}")),
    }
}

fn parse_opt<T: FromStr>(key: &str) -> Result<Option<T>>
where
    T::Err: Display,
{
    var(key).map(|v| v.parse().map_err(|e| anyhow::anyhow!("{key}='{v}': {e}"))).transpose()
}
