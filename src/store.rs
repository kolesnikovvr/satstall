//! Orders, the address counter and delivered keys: one JSON file, replaced atomically.

use crate::config::{Config, Goods, Product, read_keys};
use crate::esplora::Payment;
use crate::keys::Network;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const HOUR: u64 = 3600;
/// How long a new order is watched before someone has to open its page again.
pub const WATCH: u64 = 72 * HOUR;
const REARM: u64 = 2 * HOUR;
/// How long an unpaid order holds a licence key back from other buyers.
const RESERVE: u64 = HOUR;
/// Block timestamps may lag real time; transactions older than this before the order
/// cannot be payments for it (the address was used earlier, e.g. after a lost state file).
const CLOCK_SLACK: u64 = 2 * HOUR;

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is before 1970")
        .as_secs()
}

/// What the explorer reports for one address, split by how final it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Funds {
    pub mempool: u64,
    /// In a block, but with fewer confirmations than required.
    pub shallow: u64,
    pub confirmed: u64,
    /// Fewest confirmations among the shallow payments.
    pub depth: u32,
    /// Mined too long before the order to be a payment for it. Not counted anywhere else.
    #[serde(default)]
    pub ignored: u64,
}

impl Funds {
    pub fn total(&self) -> u64 {
        self.mempool.saturating_add(self.shallow).saturating_add(self.confirmed)
    }

    pub fn evaluate(payments: &[Payment], tip: u32, needed: u32, created_at: u64) -> Funds {
        let mut f = Funds::default();
        let mut depth = u32::MAX;
        for p in payments {
            let Some(height) = p.height else {
                f.mempool = f.mempool.saturating_add(p.sats);
                continue;
            };
            if p.block_time.is_some_and(|t| t.saturating_add(CLOCK_SLACK) < created_at) {
                f.ignored = f.ignored.saturating_add(p.sats);
                continue;
            }
            // Zero if a block arrived between the two explorer requests.
            let confirmations = tip.saturating_add(1).saturating_sub(height);
            if confirmations >= needed {
                f.confirmed = f.confirmed.saturating_add(p.sats);
            } else {
                f.shallow = f.shallow.saturating_add(p.sats);
                depth = depth.min(confirmations);
            }
        }
        f.depth = if depth == u32::MAX { 0 } else { depth };
        f
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Key,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub token: String,
    pub account: String,
    pub index: u32,
    pub address: String,
    pub product_id: String,
    pub product_name: String,
    pub kind: Kind,
    pub price_sats: u64,
    pub created_at: u64,
    pub watch_until: u64,
    pub funds: Funds,
    pub paid_at: Option<u64>,
    pub key: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Waiting,
    Mempool,
    Confirming,
    Underpaid { remaining: u64 },
    Paid,
}

impl Order {
    pub fn status(&self) -> Status {
        let f = &self.funds;
        if self.paid_at.is_some() {
            Status::Paid
        } else if f.total() == 0 {
            Status::Waiting
        } else if f.total() < self.price_sats {
            Status::Underpaid { remaining: self.price_sats - f.total() }
        } else if f.confirmed.saturating_add(f.shallow) >= self.price_sats {
            Status::Confirming
        } else {
            Status::Mempool
        }
    }

    pub fn owed_key(&self) -> bool {
        self.kind == Kind::Key && self.paid_at.is_some() && self.key.is_none()
    }

    pub fn watched(&self, now: u64) -> bool {
        self.paid_at.is_none() && (now < self.watch_until || self.funds.total() > 0)
    }

    /// Checked every round and counted towards max_open_orders. Other watched orders are
    /// checked rarely, so abandoned ones cannot fill the shop. A partial payment stops
    /// counting after the normal watch period, or a little dust could hold a place forever.
    pub fn active(&self, now: u64, viewed: &HashSet<String>) -> bool {
        self.watched(now)
            && (now < self.created_at + HOUR
                || viewed.contains(&self.token)
                || self.funds.total() >= self.price_sats
                || self.funds.total() > 0 && now < self.watch_until)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    version: u32,
    network: Network,
    /// Next unused address index for each account key ever configured.
    next_index: BTreeMap<String, u32>,
    pub orders: Vec<Order>,
}

/// Why a purchase cannot start; shown to the buyer.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Busy,
    SoldOut,
}

impl State {
    fn new(network: Network) -> State {
        State { version: 1, network, next_index: BTreeMap::new(), orders: Vec::new() }
    }

    fn validate(&self, network: Network) -> Result<()> {
        ensure!(self.version == 1, "unsupported state version {}", self.version);
        ensure!(
            self.network == network,
            "it belongs to {} but the config says {}; use a separate data_dir per network",
            self.network.name(),
            network.name()
        );
        let mut seen = HashSet::new();
        let mut keys = HashSet::new();
        for o in &self.orders {
            ensure!(
                self.next_index.get(&o.account).is_some_and(|&n| o.index < n),
                "address counter is behind order {}",
                o.index
            );
            ensure!(
                seen.insert(o.token.as_str()) && seen.insert(o.address.as_str()),
                "order {} is duplicated",
                o.index
            );
            ensure!(
                o.key.as_deref().is_none_or(|k| keys.insert(k)),
                "a licence key was delivered twice (order {})",
                o.index
            );
        }
        Ok(())
    }

    fn unused<'a>(&self, keys: &'a [String]) -> Vec<&'a String> {
        let used: HashSet<&str> = self.orders.iter().filter_map(|o| o.key.as_deref()).collect();
        keys.iter().filter(|k| !used.contains(k.as_str())).collect()
    }

    /// Keys that can still be promised to a new buyer.
    pub fn stock(&self, product_id: &str, keys: &[String], now: u64) -> usize {
        let held = self.orders.iter().filter(|o| {
            o.product_id == product_id
                && (o.owed_key()
                    || o.paid_at.is_none()
                        && o.kind == Kind::Key
                        && (now < o.created_at + RESERVE || o.funds.total() >= o.price_sats))
        });
        self.unused(keys).len().saturating_sub(held.count())
    }

    pub fn full(&self, config: &Config, now: u64, viewed: &HashSet<String>) -> bool {
        self.orders.iter().filter(|o| o.active(now, viewed)).count() >= config.max_open_orders
    }

    pub fn create_order(
        &mut self,
        config: &Config,
        product: &Product,
        now: u64,
        viewed: &HashSet<String>,
    ) -> Result<std::result::Result<Order, Refusal>> {
        if self.full(config, now, viewed) {
            return Ok(Err(Refusal::Busy));
        }
        let kind = match &product.goods {
            Goods::File(_) => Kind::File,
            Goods::Keys(path) => {
                if self.stock(&product.id, &read_keys(path)?, now) == 0 {
                    return Ok(Err(Refusal::SoldOut));
                }
                Kind::Key
            }
        };
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|e| anyhow!("no system randomness: {e}"))?;
        let next = self.next_index.entry(config.account.id().to_string()).or_default();
        let index = *next;
        let address = config.account.address(index)?;
        *next += 1;
        let order = Order {
            token: hex::encode(random),
            account: config.account.id().to_string(),
            index,
            address,
            product_id: product.id.clone(),
            product_name: product.name.clone(),
            kind,
            price_sats: product.price_sats,
            created_at: now,
            watch_until: now + WATCH,
            funds: Funds::default(),
            paid_at: None,
            key: None,
        };
        self.orders.push(order.clone());
        Ok(Ok(order))
    }

    pub fn order(&self, token: &str) -> Option<&Order> {
        self.orders.iter().find(|o| o.token == token)
    }

    fn order_mut(&mut self, token: &str) -> Option<&mut Order> {
        self.orders.iter_mut().find(|o| o.token == token)
    }

    /// Records an explorer answer. A paid order stays paid.
    pub fn record(&mut self, token: &str, funds: Funds, now: u64) {
        if let Some(o) = self.order_mut(token).filter(|o| o.paid_at.is_none()) {
            o.funds = funds;
            if funds.confirmed >= o.price_sats {
                o.paid_at = Some(now);
            }
        }
    }

    pub fn rearm(&mut self, token: &str, now: u64) {
        if let Some(o) = self.order_mut(token).filter(|o| o.paid_at.is_none()) {
            o.watch_until = o.watch_until.max(now + REARM);
        }
    }

    /// Hands unused keys to paid orders, oldest payment first.
    pub fn assign_keys(&mut self, product_id: &str, keys: &[String]) {
        let mut owed: Vec<usize> = (0..self.orders.len())
            .filter(|&i| self.orders[i].owed_key() && self.orders[i].product_id == product_id)
            .collect();
        owed.sort_by_key(|&i| self.orders[i].paid_at);
        let free: Vec<String> = self.unused(keys).into_iter().cloned().collect();
        for (i, key) in owed.into_iter().zip(free) {
            self.orders[i].key = Some(key);
        }
    }
}

pub struct Store {
    state: Mutex<State>,
    path: PathBuf,
    _lock: File,
}

impl Store {
    pub fn open(dir: &Path, network: Network) -> Result<Store> {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let lock_path = dir.join("satstall.lock");
        let mut lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("cannot open {}", lock_path.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                bail!("another satstall is already using {}", dir.display())
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("cannot lock {}", lock_path.display()));
            }
        }
        let path = dir.join("state.json");
        let state = match read_state(&path, network)? {
            Some(state) => state,
            None => {
                // The lock file gets its marker only after a state file has existed.
                let mut marker = String::new();
                lock.read_to_string(&mut marker)?;
                ensure!(
                    marker.is_empty(),
                    "{} is missing, but this data_dir has been used before. Restore it from a \
                     backup: starting over would reuse payment addresses",
                    path.display()
                );
                let state = State::new(network);
                write_state(&path, &state)?;
                state
            }
        };
        if lock.metadata()?.len() == 0 {
            lock.write_all(b"state.json created\n")?;
            lock.sync_all()?;
        }
        Ok(Store { state: Mutex::new(state), path, _lock: lock })
    }

    pub fn read(&self) -> MutexGuard<'_, State> {
        // Updates replace the state in one step, so a panic cannot leave it half-changed.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Applies a change only once it is safely on disk.
    pub fn update<T>(&self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut state = self.read();
        let mut next = state.clone();
        let value = change(&mut next)?;
        if next != *state {
            write_state(&self.path, &next)?;
            *state = next;
        }
        Ok(value)
    }
}

/// None if there is no state file yet. Anything unreadable is an error, never a fresh start.
pub fn read_state(path: &Path, network: Network) -> Result<Option<State>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let state = serde_json::from_slice::<State>(&bytes)
        .map_err(|e| anyhow!("not valid JSON state (line {}, column {})", e.line(), e.column()))
        .and_then(|s| s.validate(network).map(|()| s))
        .with_context(|| {
            format!(
                "refusing to use {}; restore it from a backup, do not delete it, or payment \
                 addresses will be reused",
                path.display()
            )
        })?;
    Ok(Some(state))
}

/// How long a save waits for another program to let go of the state file.
const BUSY_WAIT: Duration = Duration::from_millis(1500);

/// On Windows, backup tools and virus scanners can briefly block opening or replacing a file.
fn while_busy<T>(mut action: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let deadline = Instant::now() + BUSY_WAIT;
    loop {
        match action() {
            // Access denied, sharing violation, lock violation.
            Err(e)
                if cfg!(windows)
                    && matches!(e.raw_os_error(), Some(5 | 32 | 33))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

fn write_state(path: &Path, state: &State) -> Result<()> {
    let temp = path.with_extension("json.tmp");
    let write = || -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = while_busy(|| options.open(&temp))?;
        file.write_all(&serde_json::to_vec_pretty(state)?)?;
        file.sync_all()?;
        drop(file);
        while_busy(|| fs::rename(&temp, path))?;
        #[cfg(unix)]
        File::open(path.parent().expect("state file has a directory"))?.sync_all()?;
        Ok(())
    };
    write().with_context(|| format!("cannot save {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::tests::{ZPUB, with_version};

    fn pay(sats: u64, height: Option<u32>) -> Payment {
        Payment { sats, height, block_time: height.map(|_| 1_000_000) }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("satstall-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config(dir: &Path, keys: &str, max: usize) -> Config {
        fs::write(dir.join("keys.txt"), keys).unwrap();
        let tpub = with_version(ZPUB, 0x0435_87CF);
        let text = format!(
            "title='T'\nnetwork='regtest'\nxpub='{tpub}'\nesplora_url='http://127.0.0.1:1'\n\
             max_open_orders={max}\n[[product]]\nid='k'\nname='K'\nprice_sats=5000\nkeys_file='keys.txt'"
        );
        Config::parse(&text, dir).unwrap()
    }

    fn order(price: u64) -> Order {
        Order {
            token: "t".into(),
            account: "a".into(),
            index: 0,
            address: "x".into(),
            product_id: "p".into(),
            product_name: "P".into(),
            kind: Kind::File,
            price_sats: price,
            created_at: 1_000_000,
            watch_until: 2_000_000,
            funds: Funds::default(),
            paid_at: None,
            key: None,
        }
    }

    #[test]
    fn payment_evaluation() {
        let status = |payments: &[Payment], tip, needed| {
            let mut state = State::new(Network::Regtest);
            state.orders.push(order(5000));
            state.record("t", Funds::evaluate(payments, tip, needed, 1_000_000), 1);
            state.orders[0].status()
        };
        assert_eq!(status(&[], 100, 1), Status::Waiting);
        assert_eq!(status(&[pay(5000, None)], 100, 1), Status::Mempool);
        assert_eq!(status(&[pay(5000, Some(100))], 100, 1), Status::Paid);
        assert_eq!(status(&[pay(5000, Some(100))], 100, 2), Status::Confirming);
        assert_eq!(status(&[pay(5000, Some(99))], 100, 2), Status::Paid);
        // The block arrived after the tip was read.
        assert_eq!(status(&[pay(5000, Some(101))], 100, 1), Status::Confirming);
        let short = Status::Underpaid { remaining: 1 };
        assert_eq!(status(&[pay(4999, Some(90))], 100, 1), short);
        assert_eq!(status(&[pay(4000, Some(90)), pay(999, None)], 100, 1), short);
        assert_eq!(status(&[pay(4000, Some(90)), pay(1000, None)], 100, 1), Status::Mempool);
        assert_eq!(status(&[pay(4000, Some(90)), pay(1000, Some(91))], 100, 1), Status::Paid);
        assert_eq!(status(&[pay(u64::MAX, None), pay(9, None)], 100, 1), Status::Mempool);
    }

    #[test]
    fn ignores_payments_older_than_the_order() {
        let f = Funds::evaluate(&[pay(5000, Some(90))], 100, 1, 1_000_000 + CLOCK_SLACK + 1);
        assert_eq!(f, Funds { ignored: 5000, ..Funds::default() });
        assert_eq!(f.total(), 0);
    }

    #[test]
    fn paid_is_final() {
        let mut state = State::new(Network::Regtest);
        state.orders.push(order(5000));
        state.record("t", Funds { confirmed: 5000, ..Funds::default() }, 7);
        state.record("t", Funds::default(), 8);
        assert_eq!((state.orders[0].status(), state.orders[0].paid_at), (Status::Paid, Some(7)));
    }

    #[test]
    fn keys_are_assigned_once_and_survive_restart() {
        let dir = temp("keys");
        let c = config(&dir, "K1\nK1\n\nK2\n", 10);
        let p = &c.products[0];
        let store = Store::open(&dir, Network::Regtest).unwrap();
        let buy = |now| store.update(|s| s.create_order(&c, p, now, &HashSet::new())).unwrap();
        let (a, b) = (buy(0).unwrap(), buy(0).unwrap());
        assert_ne!(a.address, b.address);
        assert_eq!(a.token.len(), 32);
        assert_eq!(buy(1), Err(Refusal::SoldOut), "both keys are reserved");
        let late = buy(RESERVE).unwrap(); // reservations expired, so this one may oversell
        let paid = Funds { confirmed: 5000, ..Funds::default() };
        let settle = |store: &Store, keys: &str| {
            fs::write(dir.join("keys.txt"), keys).unwrap();
            let keys = read_keys(&dir.join("keys.txt")).unwrap();
            store
                .update(|s| {
                    s.assign_keys("k", &keys);
                    Ok(())
                })
                .unwrap();
        };
        for (n, o) in [&b, &a, &late].into_iter().enumerate() {
            store
                .update(|s| {
                    s.record(&o.token, paid, n as u64);
                    Ok(())
                })
                .unwrap();
        }
        settle(&store, "K1\nK2");
        assert!(Store::open(&dir, Network::Regtest).is_err(), "second instance must be refused");
        drop(store);

        let store = Store::open(&dir, Network::Regtest).unwrap();
        let key = |o: &Order| store.read().order(&o.token).unwrap().key.clone();
        assert_eq!(key(&b).as_deref(), Some("K1"));
        assert_eq!(key(&a).as_deref(), Some("K2"));
        assert!(store.read().order(&late.token).unwrap().owed_key());
        settle(&store, "K2\nK1\nK3");
        assert_eq!(key(&late).as_deref(), Some("K3"));
        assert_eq!(key(&b).as_deref(), Some("K1"));
        let next = store.update(|s| s.create_order(&c, p, 0, &HashSet::new())).unwrap();
        assert_eq!(next, Err(Refusal::SoldOut));
        assert_eq!(store.read().next_index[c.account.id()], 3);
    }

    #[cfg(windows)]
    #[test]
    fn saving_waits_for_a_program_that_holds_the_state_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp("held");
        let path = dir.join("state.json");
        let c = config(&dir, "K1\nK2", 10);
        let store = Store::open(&dir, Network::Regtest).unwrap();
        // Shares reading and writing, but not deleting or replacing.
        let hold = || OpenOptions::new().read(true).share_mode(3).open(&path).unwrap();
        let buy = || store.update(|s| s.create_order(&c, &c.products[0], 0, &HashSet::new()));

        let held = hold();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        assert_eq!(buy().unwrap().unwrap().index, 0);
        release.join().unwrap();

        // Held for too long: an error, and nothing changes in memory or on disk.
        let before = fs::read(&path).unwrap();
        let held = hold();
        assert!(buy().is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(store.read().orders.len(), 1);
        drop(held);
        assert_eq!(buy().unwrap().unwrap().index, 1);
    }

    #[test]
    fn a_raised_address_counter_is_accepted() {
        let dir = temp("raised");
        let path = dir.join("state.json");
        let c = config(&dir, "K1\nK2", 10);
        let buy = |store: &Store| {
            store.update(|s| s.create_order(&c, &c.products[0], 0, &HashSet::new()))
        };
        let store = Store::open(&dir, Network::Regtest).unwrap();
        buy(&store).unwrap().unwrap();
        drop(store);
        let counter = |n| format!("\"{}\": {n}", c.account.id());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(&counter(1)));
        fs::write(&path, text.replace(&counter(1), &counter(500))).unwrap();
        let order = buy(&Store::open(&dir, Network::Regtest).unwrap()).unwrap().unwrap();
        assert_eq!((order.index, order.address), (500, c.account.address(500).unwrap()));
    }

    #[test]
    fn abandoned_orders_do_not_fill_the_shop() {
        let dir = temp("limit");
        let c = config(&dir, "K1\nK2\nK3", 1);
        let p = &c.products[0];
        let nobody = HashSet::new();
        let mut s = State::new(Network::Regtest);
        let first = s.create_order(&c, p, 0, &nobody).unwrap().unwrap();
        assert_eq!(s.create_order(&c, p, HOUR - 1, &nobody).unwrap(), Err(Refusal::Busy));
        // An hour later it counts only while someone looks at it or money was seen.
        assert!(!s.full(&c, HOUR, &nobody));
        assert!(s.full(&c, HOUR, &HashSet::from([first.token.clone()])));
        s.orders[0].funds.mempool = 1;
        assert!(s.full(&c, HOUR, &nobody));
        s.orders[0].funds.mempool = 0;
        assert!(s.create_order(&c, p, HOUR, &nobody).unwrap().is_ok());
    }

    #[test]
    fn orders_with_funds_stay_watched_until_paid() {
        let mut s = State::new(Network::Regtest);
        s.orders.push(Order { watch_until: 100, ..order(5000) });
        assert!(s.orders[0].watched(99) && !s.orders[0].watched(100));
        s.rearm("t", 100);
        assert!(s.orders[0].watched(100));
        s.record("t", Funds { mempool: 1, ..Funds::default() }, 0);
        assert!(s.orders[0].watched(u64::MAX));
        s.record("t", Funds { confirmed: 5000, ..Funds::default() }, 0);
        assert!(!s.orders[0].watched(0));
    }

    #[test]
    fn damaged_or_missing_state_stops_startup() {
        let dir = temp("corrupt");
        let path = dir.join("state.json");
        let open = || Store::open(&dir, Network::Regtest).map(|_| ()).map_err(|e| format!("{e:#}"));
        open().unwrap();
        let good = fs::read(&path).unwrap();
        for bad in [&b""[..], b"{", b"{}", &good[..good.len() - 3]] {
            fs::write(&path, bad).unwrap();
            assert!(open().unwrap_err().contains("backup"));
            assert_eq!(fs::read(&path).unwrap(), bad, "must not be overwritten");
        }
        fs::remove_file(&path).unwrap();
        assert!(open().unwrap_err().contains("used before"));
        fs::write(&path, &good).unwrap();
        open().unwrap();
        assert!(Store::open(&dir, Network::Signet).is_err());
    }
}
