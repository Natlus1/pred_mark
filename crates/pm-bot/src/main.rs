//! Polymarket neg-risk market maker.
//!
//! Wiring only: every decision lives in a library crate so it can be tested without a
//! runtime or a socket.

mod config;
mod run;
mod scan;

use std::env;

use anyhow::{Context, Result};
use config::{Command, Config};
use pm_core::Outcome;
use tracing_subscriber::{EnvFilter, fmt::format::FmtSpan};

#[tokio::main]
async fn main() -> Result<()> {
    // The SDK and the WebSocket stack each pull in a rustls provider. Choose one
    // explicitly so binaries stay deterministic when both are linked.
    let _ = rustls::crypto::ring::default_provider().install_default();
    dotenvy::dotenv().ok();
    init_tracing();

    let config = match Config::parse(env::args().skip(1)) {
        Ok(config) => config,
        Err(error) => {
            // Configuration errors go to stderr in plain text rather than through
            // tracing: they happen before the operator has any reason to be reading
            // structured logs, and the live-gate refusals in particular must be
            // impossible to miss.
            eprintln!("configuration error: {error}");
            std::process::exit(2);
        }
    };

    if config.mode.sends_real_orders() {
        tracing::warn!(
            capital = %config.limits.capital,
            worst_case_loss_limit = %config.limits.worst_case_loss_limit(),
            per_event_limit = %config.limits.per_event_limit(),
            per_market_limit = %config.limits.per_market_limit(),
            "LIVE MODE: orders will be sent to the venue with real money"
        );
    } else {
        tracing::info!(mode = %config.mode, "no order will leave this process");
    }

    match config.command {
        Command::Discover => discover(&config).await,
        Command::Scan => scan::run(&config, config.scan_every).await,
        Command::Run => {
            let event_ref = config.event.as_deref().context("run requires --event")?;
            let event = pm_md::resolve_event(event_ref)
                .await
                .with_context(|| format!("resolving event {event_ref}"))?;
            run::run(&config, event).await
        }
        Command::Credentials => pm_venue_live::print_clob_credentials().await,
    }
}

fn init_tracing() {
    // Default to info for our crates and warn elsewhere, overridable with RUST_LOG.
    // `pm`, not `pm_bot`: the target is the *binary* crate name from `[[bin]]`, and
    // naming the package instead silently suppressed every `info!` in this binary.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(
            "warn,pm=info,pm_core=info,pm_md=info,pm_oms=info,pm_risk=info,pm_engine=info",
        )
    });

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_span_events(FmtSpan::CLOSE)
        .with_target(true)
        .with_writer(std::io::stderr)
        .init();
}

/// Resolves an event and prints its contract graph.
///
/// Read-only and credential-free, so it doubles as the check that our Gamma field
/// mapping still matches what the venue actually returns.
async fn discover(config: &Config) -> Result<()> {
    let event_ref = config
        .event
        .as_deref()
        .context("discover requires --event")?;

    let event = pm_md::resolve_event(event_ref)
        .await
        .with_context(|| format!("resolving event {event_ref}"))?;

    let space = event.outcome_space()?;

    println!("event:     {}", event.title);
    println!("slug:      {}", event.slug);
    println!("neg-risk:  {}", event.neg_risk);
    if let Some(id) = &event.neg_risk_market_id {
        println!("neg-risk market id: {id}");
    }
    println!("ends:      {}", event.end_date.as_deref().unwrap_or("-"));
    println!(
        "markets:   {} deployed ({} quotable), {} undeployed placeholders excluded",
        event.markets.len(),
        event.quotable_markets().count(),
        event.undeployed_markets,
    );

    // Exhaustiveness is a property of the *deployed* set, not of the venue's neg-risk
    // flag: the catch-all market is itself usually undeployed, so the listed outcomes
    // rarely cover every possibility on their own.
    println!(
        "state space |Omega| = {} (exhaustive: {})",
        space.len(),
        if space.is_exhaustive() {
            "yes"
        } else {
            "no, a catch-all state absorbs the undeployed outcomes"
        }
    );
    println!(
        "neg-risk conversion available: {}",
        if space.neg_risk_group().is_some() {
            "yes"
        } else {
            "no"
        }
    );
    println!();

    for market in &event.markets {
        let flags = [
            market.is_quotable().then_some("quotable"),
            market.is_neg_risk_catchall.then_some("catch-all"),
            market.lifecycle.is_resolving().then_some("RESOLVING"),
            market.fees.makers_are_free().then_some("maker-free"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ");

        println!("[{:>2}] {}", market.index.get(), market.question);
        println!("     condition: {}", market.condition_id);
        println!(
            "     tick={} min_size={} fee_rate={} flags=[{flags}]",
            market.grid.tick.get(),
            market.grid.min_size,
            market.fees.rate,
        );
        println!(
            "     YES {}  NO {}",
            market.token(Outcome::Yes).id,
            market.token(Outcome::No).id
        );
        match &market.rewards {
            Some(rewards) => println!(
                "     rewards: {}/day within {}c of mid, min size {}",
                rewards.daily_rate, rewards.max_spread_cents, rewards.min_size
            ),
            None => println!("     rewards: none"),
        }
        if let Some(price) = market.initial_yes_price {
            println!("     last YES mark: {price}");
        }
        println!();
    }

    // The neg-risk consistency check, over deployed markets only. Including the
    // placeholders would make this meaningless: Gamma prices them inconsistently, at
    // 0.0 here and 0.50 in the Serbian prime-minister event, where a naive sum reads
    // 20.5 against a true 0.985.
    if event.neg_risk {
        let sum: rust_decimal::Decimal = event
            .markets
            .iter()
            .filter_map(|market| market.initial_yes_price)
            .sum();
        println!(
            "sum of YES marks across {} deployed markets = {sum}",
            event.markets.len()
        );
        println!("  (any shortfall below 1 is the probability of an undeployed outcome)");
    }

    Ok(())
}
