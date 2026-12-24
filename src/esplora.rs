//! Read-only Esplora client and the background payment watcher.

use crate::App;
use crate::config::{Config, Goods, read_keys};
use crate::store::{Funds, Kind, Order, now};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::thread::sleep;
use std::time::{Duration, Instant};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// Esplora returns confirmed transactions in pages of this size.
const PAGE: usize = 25;
const MAX_PAGES: usize = 10;
const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// Interval for unpaid orders nobody has looked at recently.
const IDLE_POLL: Duration = Duration::from_secs(600);
/// Most such orders per round, so a long backlog cannot delay the active ones.
const IDLE_PER_ROUND: usize = 20;
/// First retry of a failed chain check; later ones back off.
const CHAIN_RETRY: Duration = Duration::from_secs(5);
/// Failures in a row after which the explorer itself is assumed to be in trouble.
const MAX_FAILURES: usize = 3;

/// One transaction's total output to the watched address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Payment {
    pub sats: u64,
    pub height: Option<u32>,
    pub block_time: Option<u64>,
}

#[derive(Deserialize)]
struct Tx {
    txid: String,
    vout: Vec<Out>,
    status: TxStatus,
}

#[derive(Deserialize)]
struct Out {
    scriptpubkey_address: Option<String>,
    value: u64,
}

#[derive(Deserialize)]
struct TxStatus {
    confirmed: bool,
    block_height: Option<u32>,
    block_time: Option<u64>,
}

pub struct Esplora {
    agent: ureq::Agent,
    base: String,
    pause: Duration,
}

impl Esplora {
    pub fn new(config: &Config) -> Esplora {
        let tls = if cfg!(windows) {
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build()
        } else {
            TlsConfig::default()
        };
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .user_agent(concat!("satstall/", env!("CARGO_PKG_VERSION")))
            .tls_config(tls)
            .build()
            .into();
        let local = config.network.genesis().is_none();
        let pause = Duration::from_millis(if local { 10 } else { 400 });
        Esplora { agent, base: config.esplora_url.clone(), pause }
    }

    fn get(&self, path: &str) -> Result<ureq::Body, ureq::Error> {
        Ok(self.agent.get(format!("{}{path}", self.base)).call()?.into_body())
    }

    pub fn tip(&self) -> Result<u32> {
        let text = self.get("/blocks/tip/height")?.read_to_string()?;
        text.trim().parse().map_err(|_| anyhow!("explorer returned an invalid block height"))
    }

    /// False if the explorer follows a different chain than the config says; an error if it
    /// could not be asked.
    pub fn right_chain(&self, config: &Config) -> Result<bool> {
        let Some(want) = config.network.genesis() else { return Ok(true) };
        let got = self
            .get("/block-height/0")
            .map_err(anyhow::Error::from)
            .and_then(|mut b| Ok(b.read_to_string()?))
            .with_context(|| format!("cannot reach the explorer at {}", self.base))?;
        let got = got.trim();
        // Anything else, such as a maintenance page, says nothing about the chain.
        ensure!(
            got.len() == 64 && got.bytes().all(|b| b.is_ascii_hexdigit()),
            "the explorer at {} did not return a block hash",
            self.base
        );
        Ok(got.eq_ignore_ascii_case(want))
    }

    pub fn wrong_chain(&self, config: &Config) -> anyhow::Error {
        anyhow!(
            "the explorer at {} is not on {}; check network and esplora_url",
            self.base,
            config.network.name()
        )
    }

    /// Payments to `address`, newest first. A failed page fails the whole call, and anything
    /// beyond MAX_PAGES is left out, so the result can only be too low.
    pub fn payments(&self, address: &str) -> Result<Vec<Payment>> {
        let mut seen = HashSet::new();
        let mut payments = Vec::new();
        let mut path = format!("/address/{address}/txs");
        for _ in 0..MAX_PAGES {
            let txs: Vec<Tx> = self.get(&path)?.read_json()?;
            let confirmed = txs.iter().filter(|t| t.status.confirmed).count();
            let last = txs.last().map(|t| t.txid.clone());
            for tx in txs {
                if !seen.insert(tx.txid.clone()) {
                    continue;
                }
                if let Some(p) = payment(&tx, address)? {
                    payments.push(p);
                }
            }
            match last {
                Some(txid) if confirmed >= PAGE => {
                    ensure!(txid.chars().all(|c| c.is_ascii_hexdigit()), "invalid txid");
                    path = format!("/address/{address}/txs/chain/{txid}");
                    sleep(self.pause);
                }
                _ => break,
            }
        }
        Ok(payments)
    }
}

fn payment(tx: &Tx, address: &str) -> Result<Option<Payment>> {
    let sats = tx
        .vout
        .iter()
        .filter(|o| o.scriptpubkey_address.as_deref() == Some(address))
        .fold(0u64, |sum, o| sum.saturating_add(o.value));
    let height = if tx.status.confirmed {
        Some(tx.status.block_height.context("confirmed transaction without a height")?)
    } else {
        None
    };
    Ok((sats > 0).then_some(Payment { sats, height, block_time: tx.status.block_time }))
}

fn rate_limited(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(ureq::Error::StatusCode(429)))
}

/// Runs on its own thread and returns only if the explorer turns out to be on the wrong chain.
/// Other failures are logged and leave orders as they were.
pub fn watch(app: &App, esplora: &Esplora) -> Result<Infallible> {
    let mut wait = CHAIN_RETRY;
    while !app.verified.load(Ordering::Relaxed) {
        sleep(wait);
        assign_keys(app);
        match esplora.right_chain(&app.config) {
            Ok(true) => {
                eprintln!("explorer: reachable and on the right chain; taking orders");
                app.verified.store(true, Ordering::Relaxed);
            }
            Ok(false) => return Err(esplora.wrong_chain(&app.config)),
            Err(e) => {
                wait = (wait * 2).min(MAX_BACKOFF);
                eprintln!("explorer: {e:#}; next try in {} s", wait.as_secs());
            }
        }
    }

    let normal = Duration::from_secs(app.config.poll_seconds);
    let mut wait = normal;
    let mut attempts = HashMap::new();
    loop {
        assign_keys(app);
        wait = match poll(app, esplora, &mut attempts) {
            Ok(()) => normal,
            Err(e) => {
                let next = (wait * 2).min(MAX_BACKOFF.max(normal));
                eprintln!("payment check: {e:#}; next try in {} s", next.as_secs());
                next
            }
        };
        sleep(wait);
    }
}

/// Orders to check now, least recently attempted first: all active ones, then a few idle ones.
fn due_orders(app: &App, attempts: &mut HashMap<String, Instant>) -> Vec<Order> {
    let time = now();
    let viewed = app.recently_viewed();
    let state = app.store.read();
    attempts.retain(|token, _| state.order(token).is_some_and(|o| o.watched(time)));
    let (mut active, mut idle): (Vec<_>, Vec<_>) =
        state.orders.iter().filter(|o| o.watched(time)).partition(|o| o.active(time, &viewed));
    idle.retain(|o| attempts.get(&o.token).is_none_or(|t| t.elapsed() >= IDLE_POLL));
    // None sorts first: never attempted.
    active.sort_by_key(|o| attempts.get(&o.token));
    idle.sort_by_key(|o| attempts.get(&o.token));
    active.into_iter().chain(idle.into_iter().take(IDLE_PER_ROUND)).cloned().collect()
}

/// One round. An error means the explorer as a whole needs a longer pause.
fn poll(app: &App, esplora: &Esplora, attempts: &mut HashMap<String, Instant>) -> Result<()> {
    let due = due_orders(app, attempts);
    if due.is_empty() {
        return Ok(());
    }
    let tip = esplora.tip()?;
    let mut failures = 0;
    let mut successes = 0;
    for order in due {
        sleep(esplora.pause);
        attempts.insert(order.token.clone(), Instant::now());
        match esplora.payments(&order.address) {
            Ok(payments) => {
                failures = 0;
                successes += 1;
                settle(app, &order, &payments, tip)?;
            }
            Err(e) if rate_limited(&e) => return Err(e),
            Err(e) => {
                eprintln!("order #{}: {e:#}", order.index);
                failures += 1;
                if failures == MAX_FAILURES {
                    // The rest goes first next time. If other addresses worked, a few broken
                    // ones are no reason to slow everybody down.
                    if successes == 0 {
                        bail!("{failures} addresses in a row failed");
                    }
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Records what the explorer said. A payment and its licence key are saved in one step.
fn settle(app: &App, order: &Order, payments: &[Payment], tip: u32) -> Result<()> {
    let funds = Funds::evaluate(payments, tip, app.config.confirmations, order.created_at);
    if funds.ignored != order.funds.ignored {
        eprintln!(
            "order #{}: ignoring {} sats at {} that were mined more than 2 hours before the order",
            order.index, funds.ignored, order.address
        );
    }
    let mut keys = None;
    if order.kind == Kind::Key && funds.confirmed >= order.price_sats {
        keys = product_keys(app, &order.product_id);
    }
    app.store.update(|s| {
        s.record(&order.token, funds, now());
        if let Some(keys) = &keys {
            s.assign_keys(&order.product_id, keys);
        }
        Ok(())
    })?;
    app.checked(&order.token);
    Ok(())
}

/// None if the product is gone or its key file cannot be read, which is logged.
fn product_keys(app: &App, product_id: &str) -> Option<Vec<String>> {
    let Goods::Keys(path) = &app.config.product(product_id)?.goods else { return None };
    read_keys(path).inspect_err(|e| eprintln!("licence keys for {product_id}: {e:#}")).ok()
}

/// Serves buyers who paid while no key was available. One product's trouble stays its own.
fn assign_keys(app: &App) {
    for product in &app.config.products {
        let owed =
            app.store.read().orders.iter().any(|o| o.owed_key() && o.product_id == product.id);
        if !owed {
            continue;
        }
        if let Some(keys) = product_keys(app, &product.id) {
            let saved = app.store.update(|s| {
                s.assign_keys(&product.id, &keys);
                Ok(())
            });
            if let Err(e) = saved {
                eprintln!("licence keys for {}: {e:#}", product.id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_outputs_to_the_address() {
        let tx: Tx = serde_json::from_str(
            r#"{"txid":"ab","vout":[
                {"scriptpubkey_address":"me","value":700},
                {"scriptpubkey_address":"other","value":9000},
                {"scriptpubkey":"6a","value":0},
                {"scriptpubkey_address":"me","value":300}],
              "status":{"confirmed":true,"block_height":5,"block_time":9}}"#,
        )
        .unwrap();
        let want = Payment { sats: 1000, height: Some(5), block_time: Some(9) };
        assert_eq!(payment(&tx, "me").unwrap(), Some(want));
        assert_eq!(payment(&tx, "absent").unwrap(), None);
    }
}
