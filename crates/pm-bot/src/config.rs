//! Configuration and the live-trading safety gate.
//!
//! The single most important rule in this file: **dry run is the default, and reaching
//! [`TradingMode::Live`] requires three independent affirmative signals.** A typo, a
//! stale shell variable, or a copied command line must not be able to put real money on
//! the book.

use std::{env, fmt, time::Duration};

use pm_core::{Qty, Usdc};
use rust_decimal::Decimal;
use thiserror::Error;

/// Environment variable that must be set to `i-understand-this-trades-real-money`
/// before `--live` is honoured.
pub const LIVE_CONFIRMATION_VAR: &str = "PM_LIVE_CONFIRM";
pub const LIVE_CONFIRMATION_VALUE: &str = "i-understand-this-trades-real-money";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unknown option: {0}")]
    UnknownOption(String),
    #[error("{option} requires a value")]
    MissingValue { option: &'static str },
    #[error("{option} must be a positive number, got {value}")]
    NotPositive { option: &'static str, value: String },
    #[error(
        "--live requires {LIVE_CONFIRMATION_VAR}={LIVE_CONFIRMATION_VALUE} in the environment. \
         Refusing to trade real money without it."
    )]
    LiveNotConfirmed,
    #[error(
        "--live requires --capital to be set explicitly. Refusing to trade without a \
         declared capital ceiling."
    )]
    LiveWithoutCapital,
    #[error("no event specified: pass --event <url-or-slug> or set POLYMARKET_EVENT_URL")]
    NoEvent,
    #[error("{0}")]
    Invalid(String),
}

/// Whether orders reach the venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TradingMode {
    /// Full strategy, simulated matching against the live book. No order ever leaves
    /// the process. This is the default and must stay the default.
    #[default]
    DryRun,
    /// Real orders, real money.
    Live,
}

impl TradingMode {
    pub fn sends_real_orders(self) -> bool {
        matches!(self, Self::Live)
    }
}

impl fmt::Display for TradingMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::DryRun => "dry-run",
            Self::Live => "LIVE",
        })
    }
}

/// What the process was asked to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Resolve an event and print its contract graph. Read-only, no credentials.
    Discover,
    /// Rank candidate markets by whether they are worth quoting.
    Scan,
    /// Run the market maker.
    Run,
    /// Create or derive CLOB API credentials.
    Credentials,
}

/// Risk limits, expressed as fractions of the capital base so the same configuration
/// scales. Absolute floors exist where a fraction is meaningless (gas, venue minimums).
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    /// Declared capital ceiling. Every fractional limit is relative to this.
    pub capital: Usdc,
    /// Worst-case loss, as a fraction of capital, at which the risk score reads 1.0.
    pub worst_case_loss_fraction: Decimal,
    /// Largest notional we will hold in any single event.
    pub per_event_fraction: Decimal,
    /// Largest notional resting in any one market.
    pub per_market_fraction: Decimal,
    /// Hard cap on open orders per market, to bound reconciliation cost.
    pub max_orders_per_market: usize,
    /// Minimum edge, in cents, required before posting a complete-set quote.
    pub min_edge_cents: Decimal,
}

impl Limits {
    /// Limits for a declared capital base.
    ///
    /// Defaults are deliberately tight for a small book: at $1,000 the worst-case-loss
    /// limit works out to $50, which is the right order of magnitude for a first live
    /// session.
    pub fn for_capital(capital: Usdc) -> Self {
        Self {
            capital,
            worst_case_loss_fraction: Decimal::new(5, 2), // 5%
            per_event_fraction: Decimal::new(50, 2),      // 50%
            per_market_fraction: Decimal::new(25, 2),     // 25%
            max_orders_per_market: 12,
            min_edge_cents: Decimal::new(5, 1), // half a cent
        }
    }

    pub fn worst_case_loss_limit(&self) -> Usdc {
        Usdc::from_decimal(
            self.capital.get() * self.worst_case_loss_fraction,
            pm_core::Rounding::ForUs,
        )
    }

    pub fn per_event_limit(&self) -> Usdc {
        Usdc::from_decimal(
            self.capital.get() * self.per_event_fraction,
            pm_core::Rounding::ForUs,
        )
    }

    pub fn per_market_limit(&self) -> Usdc {
        Usdc::from_decimal(
            self.capital.get() * self.per_market_fraction,
            pm_core::Rounding::ForUs,
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub command: Command,
    pub mode: TradingMode,
    /// Event URL or bare slug. Required for everything except `scan` and `credentials`.
    pub event: Option<String>,
    pub limits: Limits,
    /// Per-quote size ceiling. Independent of the notional limits because the venue has
    /// its own share-count minimum.
    pub max_quote_size: Qty,
    /// How long a risk state may go unrefreshed before consumers must treat it as a
    /// hard fault.
    pub max_risk_state_age: Duration,
    pub ws_url: String,
    pub clob_api_url: String,

    // --- scanner ---
    /// Events to pull from Gamma per sweep.
    pub scan_max_events: usize,
    /// Reject markets resolving further out than this.
    pub scan_max_days: Decimal,
    /// Hurdle: minimum expected daily return on tied-up capital, in basis points.
    pub scan_min_return_bps: Decimal,
    /// Repeat the scan on this interval instead of running once.
    pub scan_every: Option<Duration>,
}

const DEFAULT_WS_URL: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/market";
const DEFAULT_CLOB_API_URL: &str = "https://clob.polymarket.com";

impl Config {
    /// Parses the command line and environment.
    ///
    /// `args` excludes the program name.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, ConfigError> {
        let mut command = None;
        let mut requested_live = false;
        let mut event = None;
        let mut capital: Option<Decimal> = None;
        let mut max_quote_size: Option<Decimal> = None;
        let mut scan_max_events = 300usize;
        let mut scan_max_days = Decimal::from(14);
        let mut scan_min_return_bps = Decimal::from(10);
        let mut scan_every: Option<Duration> = None;

        let mut args = args.into_iter().peekable();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "discover" => command = Some(Command::Discover),
                "scan" => command = Some(Command::Scan),
                "run" => command = Some(Command::Run),
                "credentials" => command = Some(Command::Credentials),

                "--live" => requested_live = true,
                "--dry-run" => requested_live = false,

                "--event" => {
                    event = Some(args.next().ok_or(ConfigError::MissingValue {
                        option: "--event",
                    })?)
                }
                "--max-events" => {
                    let raw = args.next().ok_or(ConfigError::MissingValue {
                        option: "--max-events",
                    })?;
                    scan_max_events = raw.parse().map_err(|_| ConfigError::NotPositive {
                        option: "--max-events",
                        value: raw.clone(),
                    })?;
                }
                "--max-days" => {
                    let raw = args.next().ok_or(ConfigError::MissingValue {
                        option: "--max-days",
                    })?;
                    scan_max_days = parse_positive(&raw, "--max-days")?;
                }
                "--min-return-bps" => {
                    let raw = args.next().ok_or(ConfigError::MissingValue {
                        option: "--min-return-bps",
                    })?;
                    scan_min_return_bps = raw.parse().map_err(|_| ConfigError::NotPositive {
                        option: "--min-return-bps",
                        value: raw.clone(),
                    })?;
                }
                "--every" => {
                    let raw = args.next().ok_or(ConfigError::MissingValue {
                        option: "--every",
                    })?;
                    scan_every = Some(parse_duration(&raw)?);
                }
                "--capital" => {
                    let raw = args.next().ok_or(ConfigError::MissingValue {
                        option: "--capital",
                    })?;
                    capital = Some(parse_positive(&raw, "--capital")?);
                }
                "--max-quote-size" => {
                    let raw = args.next().ok_or(ConfigError::MissingValue {
                        option: "--max-quote-size",
                    })?;
                    max_quote_size = Some(parse_positive(&raw, "--max-quote-size")?);
                }

                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => return Err(ConfigError::UnknownOption(other.to_owned())),
            }
        }

        let command = command.unwrap_or(Command::Scan);

        // --- the live gate ---
        //
        // Three independent signals are required, so that no single mistake can arm
        // real trading: the flag, an environment confirmation phrase, and an explicit
        // capital ceiling.
        let mode = if requested_live {
            let confirmed = env::var(LIVE_CONFIRMATION_VAR)
                .map(|value| value.trim() == LIVE_CONFIRMATION_VALUE)
                .unwrap_or(false);
            if !confirmed {
                return Err(ConfigError::LiveNotConfirmed);
            }
            if capital.is_none() {
                return Err(ConfigError::LiveWithoutCapital);
            }
            TradingMode::Live
        } else {
            TradingMode::DryRun
        };

        let event = event.or_else(|| env::var("POLYMARKET_EVENT_URL").ok());
        if event.is_none() && matches!(command, Command::Discover | Command::Run) {
            return Err(ConfigError::NoEvent);
        }

        let capital = Usdc::from_decimal(
            capital.unwrap_or_else(|| Decimal::from(1_000)),
            pm_core::Rounding::ForUs,
        );

        Ok(Self {
            command,
            mode,
            event,
            limits: Limits::for_capital(capital),
            max_quote_size: Qty::new(max_quote_size.unwrap_or_else(|| Decimal::from(50)))
                .map_err(|error| ConfigError::Invalid(error.to_string()))?,
            max_risk_state_age: Duration::from_secs(5),
            scan_max_events,
            scan_max_days,
            scan_min_return_bps,
            scan_every,
            ws_url: env::var("POLYMARKET_WS_URL").unwrap_or_else(|_| DEFAULT_WS_URL.to_owned()),
            clob_api_url: env::var("CLOB_API_URL")
                .unwrap_or_else(|_| DEFAULT_CLOB_API_URL.to_owned()),
        })
    }
}

/// Parses a duration like `30s`, `15m`, `2h`. A bare number is read as seconds.
fn parse_duration(raw: &str) -> Result<Duration, ConfigError> {
    let trimmed = raw.trim();
    let (value, multiplier) = match trimmed.chars().last() {
        Some('s') => (&trimmed[..trimmed.len() - 1], 1u64),
        Some('m') => (&trimmed[..trimmed.len() - 1], 60),
        Some('h') => (&trimmed[..trimmed.len() - 1], 3_600),
        _ => (trimmed, 1),
    };
    let seconds: u64 = value.parse().map_err(|_| ConfigError::NotPositive {
        option: "--every",
        value: raw.to_owned(),
    })?;
    if seconds == 0 {
        return Err(ConfigError::NotPositive {
            option: "--every",
            value: raw.to_owned(),
        });
    }
    Ok(Duration::from_secs(seconds * multiplier))
}

fn parse_positive(raw: &str, option: &'static str) -> Result<Decimal, ConfigError> {
    let value: Decimal = raw.parse().map_err(|_| ConfigError::NotPositive {
        option,
        value: raw.to_owned(),
    })?;
    if value <= Decimal::ZERO {
        return Err(ConfigError::NotPositive {
            option,
            value: raw.to_owned(),
        });
    }
    Ok(value)
}

fn print_help() {
    println!(
        r#"pm -- Polymarket neg-risk market maker

USAGE:
    pm <COMMAND> [OPTIONS]

COMMANDS:
    discover      Resolve an event and print its contract graph (read-only)
    scan          Rank markets by whether they are worth quoting
    run           Run the market maker
    credentials   Create or derive CLOB API credentials

OPTIONS:
    --event <URL|SLUG>     Polymarket event to operate on
    --capital <USDC>       Declared capital ceiling (default 1000)
    --max-quote-size <N>   Largest single quote, in shares (default 50)

SCAN OPTIONS:
    --max-events <N>       Events to crawl per sweep (default 300)
    --max-days <N>         Ignore markets resolving beyond this (default 14)
    --min-return-bps <N>   Hurdle in basis points per day (default 10)
    --every <DURATION>     Repeat the scan, e.g. 15m, 1h, 30s
    --dry-run              Simulate execution (DEFAULT)
    --live                 Send real orders -- see below
    -h, --help             Print this help

LIVE TRADING:
    --live is refused unless BOTH of these also hold:
      1. {LIVE_CONFIRMATION_VAR}={LIVE_CONFIRMATION_VALUE}
      2. --capital is given explicitly

    Without --live the process cannot send an order, whatever else is configured."#
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(raw: &str) -> Vec<String> {
        raw.split_whitespace().map(ToOwned::to_owned).collect()
    }

    /// The live gate reads process-wide environment, so these tests must not run
    /// concurrently with each other. Each one sets the variable it needs.
    fn with_confirmation<T>(value: Option<&str>, body: impl FnOnce() -> T) -> T {
        let previous = env::var(LIVE_CONFIRMATION_VAR).ok();
        match value {
            // SAFETY: single-threaded within this guarded section; tests using it are
            // serialised by the mutex below.
            Some(value) => unsafe { env::set_var(LIVE_CONFIRMATION_VAR, value) },
            None => unsafe { env::remove_var(LIVE_CONFIRMATION_VAR) },
        }
        let result = body();
        match previous {
            Some(value) => unsafe { env::set_var(LIVE_CONFIRMATION_VAR, value) },
            None => unsafe { env::remove_var(LIVE_CONFIRMATION_VAR) },
        }
        result
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn dry_run_is_the_default() {
        let config = Config::parse(args("discover --event some-slug")).unwrap();
        assert_eq!(config.mode, TradingMode::DryRun);
        assert!(!config.mode.sends_real_orders());
    }

    #[test]
    fn live_is_refused_without_the_environment_confirmation() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        with_confirmation(None, || {
            let result = Config::parse(args("run --event s --capital 100 --live"));
            assert!(matches!(result, Err(ConfigError::LiveNotConfirmed)));
        });
    }

    #[test]
    fn live_is_refused_when_the_confirmation_phrase_is_wrong() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        with_confirmation(Some("yes"), || {
            let result = Config::parse(args("run --event s --capital 100 --live"));
            assert!(matches!(result, Err(ConfigError::LiveNotConfirmed)));
        });
    }

    #[test]
    fn live_is_refused_without_an_explicit_capital_ceiling() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        with_confirmation(Some(LIVE_CONFIRMATION_VALUE), || {
            let result = Config::parse(args("run --event s --live"));
            assert!(matches!(result, Err(ConfigError::LiveWithoutCapital)));
        });
    }

    #[test]
    fn live_requires_all_three_signals_together() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        with_confirmation(Some(LIVE_CONFIRMATION_VALUE), || {
            let config = Config::parse(args("run --event s --capital 250 --live")).unwrap();
            assert_eq!(config.mode, TradingMode::Live);
            assert!(config.mode.sends_real_orders());
            assert_eq!(config.limits.capital.get(), Decimal::from(250));
        });
    }

    #[test]
    fn a_later_dry_run_flag_disarms_an_earlier_live_flag() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        with_confirmation(Some(LIVE_CONFIRMATION_VALUE), || {
            let config =
                Config::parse(args("run --event s --capital 100 --live --dry-run")).unwrap();
            assert_eq!(config.mode, TradingMode::DryRun);
        });
    }

    #[test]
    fn limits_scale_with_the_declared_capital_base() {
        let limits = Limits::for_capital(Usdc::exact(Decimal::from(1_000)));
        assert_eq!(limits.worst_case_loss_limit().get(), Decimal::from(50));
        assert_eq!(limits.per_event_limit().get(), Decimal::from(500));
        assert_eq!(limits.per_market_limit().get(), Decimal::from(250));

        // The same configuration at a different base, without editing any threshold.
        let bigger = Limits::for_capital(Usdc::exact(Decimal::from(10_000)));
        assert_eq!(bigger.worst_case_loss_limit().get(), Decimal::from(500));
    }

    #[test]
    fn commands_requiring_an_event_reject_its_absence() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = env::var("POLYMARKET_EVENT_URL").ok();
        unsafe { env::remove_var("POLYMARKET_EVENT_URL") };

        assert!(matches!(
            Config::parse(args("run")),
            Err(ConfigError::NoEvent)
        ));
        // `scan` searches for an event, so it does not need one up front.
        assert!(Config::parse(args("scan")).is_ok());

        if let Some(value) = previous {
            unsafe { env::set_var("POLYMARKET_EVENT_URL", value) };
        }
    }

    #[test]
    fn rejects_malformed_numeric_options() {
        assert!(matches!(
            Config::parse(args("run --event s --capital 0")),
            Err(ConfigError::NotPositive { .. })
        ));
        assert!(matches!(
            Config::parse(args("run --event s --capital -5")),
            Err(ConfigError::NotPositive { .. })
        ));
        assert!(matches!(
            Config::parse(args("run --event s --capital")),
            Err(ConfigError::MissingValue { .. })
        ));
        assert!(matches!(
            Config::parse(args("run --nonsense")),
            Err(ConfigError::UnknownOption(_))
        ));
    }
}
