//! satstall: sell files and licence keys for on-chain Bitcoin from one binary.

mod config;
mod esplora;
mod keys;
mod pages;
mod store;
mod web;

use anyhow::{Context, Result, anyhow, bail, ensure};
use config::Config;
use esplora::Esplora;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use store::{Order, State, Status, Store, now};

const HELP: &str = "\
satstall - sell files and licence keys for on-chain Bitcoin

Usage: satstall <command> [--config PATH]

Commands:
  init     write a commented satstall.toml (never overwrites)
  check    validate the config, show the first receive addresses, test the explorer
  serve    run the shop
  orders   list orders

Options:
  --config PATH   config file (default: satstall.toml)
  --version       print the version
";

pub struct App {
    pub config: Config,
    pub store: Store,
    /// When each order page was last opened, to poll the ones being watched more often.
    views: Mutex<HashMap<String, Instant>>,
    /// When the explorer last answered about each order, in Unix seconds.
    checks: Mutex<HashMap<String, u64>>,
    started: u64,
    /// The explorer has proved to be on the configured chain.
    pub verified: AtomicBool,
}

impl App {
    pub fn viewed(&self, token: &str) {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        views.insert(token.to_string(), Instant::now());
    }

    pub fn recently_viewed(&self) -> HashSet<String> {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        views.retain(|_, at| at.elapsed() < Duration::from_secs(600));
        views.keys().cloned().collect()
    }

    pub fn checked(&self, token: &str) {
        let mut checks = self.checks.lock().unwrap_or_else(|e| e.into_inner());
        checks.insert(token.to_string(), now());
    }

    /// Seconds since the last successful check of an unpaid order, if that is too long.
    /// After a restart the time counts from the start, so the real gap can be longer.
    pub fn stalled(&self, order: &Order) -> Option<u64> {
        let checks = self.checks.lock().unwrap_or_else(|e| e.into_inner());
        let last = checks.get(&order.token).copied();
        let gap = now().saturating_sub(last.unwrap_or(self.started.max(order.created_at)));
        (order.paid_at.is_none() && gap > 5 * self.config.poll_seconds).then_some(gap)
    }

    /// Why new orders are not taken right now, in words for a buyer.
    pub fn paused(&self, state: &State, viewed: &HashSet<String>) -> Option<&'static str> {
        if !self.verified.load(Ordering::Relaxed) {
            Some(
                "The shop cannot check payments at the moment, so it takes no new orders. \
                 Existing orders are safe. Try again in a few minutes.",
            )
        } else if state.full(&self.config, now(), viewed) {
            Some(
                "The shop has as many open orders as it can handle, so it takes no new ones. \
                 Places free up within about an hour. Try again later.",
            )
        } else {
            None
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let mut command = None;
    let mut path = PathBuf::from("satstall.toml");
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help" | "help") => {
                print!("{HELP}");
                return Ok(());
            }
            Some("-V" | "--version") => {
                println!("satstall {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            Some("--config") => path = args.next().context("--config needs a path")?.into(),
            Some(c @ ("init" | "check" | "serve" | "orders")) if command.is_none() => {
                command = Some(c.to_string());
            }
            _ => bail!("unexpected argument {arg:?}; see satstall --help"),
        }
    }
    match command.as_deref() {
        Some("init") => init(&path),
        Some("check") => check(&path),
        Some("serve") => serve(&path),
        Some("orders") => orders(&path),
        _ => {
            print!("{HELP}");
            bail!("no command given")
        }
    }
}

fn init(path: &Path) -> Result<()> {
    let mut file = std::fs::File::create_new(path)
        .with_context(|| format!("cannot create {} (init never overwrites)", path.display()))?;
    file.write_all(config::TEMPLATE.as_bytes())?;
    println!("Wrote {}. Edit it, then run: satstall check", path.display());
    Ok(())
}

fn warnings(config: &Config) {
    if config.contact.is_none() {
        eprintln!("WARNING: no contact is set. Buyers with a problem cannot reach you.");
    }
    if config.insecure_explorer() {
        eprintln!(
            "WARNING: esplora_url uses plain http. Anyone on the network path can fake payments."
        );
    }
}

fn check(path: &Path) -> Result<()> {
    let config = Config::load(path)?;
    println!("Config is valid: {} product(s) on {}.", config.products.len(), config.network.name());
    println!("\nFirst receive addresses. They must match the ones your wallet shows:");
    for index in 0..3 {
        println!("  {index}  {}", config.account.address(index)?);
    }
    warnings(&config);
    let esplora = Esplora::new(&config);
    if !esplora.right_chain(&config)? {
        return Err(esplora.wrong_chain(&config));
    }
    let tip = esplora.tip().context("cannot read the block height from the explorer")?;
    println!("\nExplorer works: {} at height {tip}.", config.network.name());
    Ok(())
}

fn serve(path: &Path) -> Result<()> {
    let config = Config::load(path)?;
    warnings(&config);
    let store = Store::open(&config.data_dir, config.network)?;
    let esplora = Esplora::new(&config);
    let verified = match esplora.right_chain(&config) {
        Ok(true) => true,
        Ok(false) => return Err(esplora.wrong_chain(&config)),
        Err(e) => {
            eprintln!("explorer: {e:#}. Showing existing orders; new ones wait until it answers.");
            false
        }
    };
    let app = Arc::new(App {
        config,
        store,
        views: Mutex::default(),
        checks: Mutex::default(),
        started: now(),
        verified: verified.into(),
    });

    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(app.config.listen)
            .await
            .with_context(|| format!("cannot listen on {}", app.config.listen))?;
        println!("satstall is serving http://{}", listener.local_addr()?);
        std::io::stdout().flush()?;
        let watcher = app.clone();
        // If the thread panics, the sender is dropped and the receiver reports it.
        let (ended, watcher_end) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let Err(error) = esplora::watch(&watcher, &esplora);
            let _ = ended.send(error);
        });
        tokio::select! {
            result = async { axum::serve(listener, web::router(app)).await } => result?,
            end = watcher_end => {
                return Err(match end {
                    Ok(error) => error,
                    Err(_) => anyhow!("the payment watcher crashed; restart satstall"),
                });
            }
            result = stop_signal() => {
                result?;
                println!("Stopped.");
            }
        }
        Ok(())
    })
}

/// Waits for Ctrl+C or, on Unix, the SIGTERM that systemd sends.
async fn stop_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

fn orders(path: &Path) -> Result<()> {
    let config = Config::load(path)?;
    let file = config.data_dir.join("state.json");
    let state = store::read_state(&file, config.network)?;
    let orders = state.map(|s| s.orders).unwrap_or_default();
    ensure!(!orders.is_empty(), "no orders yet in {}", file.display());
    println!(
        "{:<16}  {:<17}  {:>12}  {:>12}  {:<20}  {:<62}  ORDER",
        "CREATED (UTC)", "STATUS", "PRICE", "RECEIVED", "PRODUCT", "ADDRESS"
    );
    for o in orders {
        let status = match o.status() {
            Status::Paid if o.owed_key() => "PAID, KEY PENDING",
            Status::Paid => "paid",
            Status::Waiting => "waiting",
            Status::Mempool => "in mempool",
            Status::Confirming => "confirming",
            Status::Underpaid { .. } => "underpaid",
        };
        println!(
            "{:<16}  {:<17}  {:>12}  {:>12}  {:<20}  {:<62}  /order/{}",
            utc(o.created_at),
            status,
            o.price_sats,
            o.funds.total(),
            o.product_id,
            o.address,
            o.token
        );
        if o.funds.ignored > 0 {
            println!(
                "{:<16}  ignored {} sats mined more than 2 hours before this order",
                "", o.funds.ignored
            );
        }
    }
    Ok(())
}

/// Unix seconds as "YYYY-MM-DD HH:MM" (proleptic Gregorian calendar).
fn utc(unix: u64) -> String {
    let z = unix / 86400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let (hour, minute) = (unix / 3600 % 24, unix / 60 % 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn formats_dates() {
        assert_eq!(super::utc(0), "1970-01-01 00:00");
        assert_eq!(super::utc(951_827_640), "2000-02-29 12:34");
        assert_eq!(super::utc(1_735_689_599), "2024-12-31 23:59");
    }
}
