use crate::keys::{self, Account, Network};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub const TEMPLATE: &str = include_str!("../satstall.example.toml");
const MIN_PRICE: u64 = 1_000;
const MAX_PRICE: u64 = 21_000_000 * 100_000_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    title: String,
    contact: Option<String>,
    #[serde(default = "default_listen")]
    listen: SocketAddr,
    network: Network,
    xpub: String,
    esplora_url: String,
    #[serde(default = "default_confirmations")]
    confirmations: u32,
    #[serde(default = "default_data_dir")]
    data_dir: PathBuf,
    #[serde(default = "default_max_open")]
    max_open_orders: usize,
    #[serde(default = "default_poll")]
    poll_seconds: u64,
    #[serde(default, rename = "product")]
    products: Vec<RawProduct>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProduct {
    id: String,
    name: String,
    #[serde(default)]
    description: String,
    price_sats: u64,
    file: Option<PathBuf>,
    keys_file: Option<PathBuf>,
}

fn default_listen() -> SocketAddr {
    ([127, 0, 0, 1], 8402).into()
}
fn default_confirmations() -> u32 {
    1
}
fn default_data_dir() -> PathBuf {
    "data".into()
}
fn default_max_open() -> usize {
    100
}
fn default_poll() -> u64 {
    30
}

pub struct Config {
    pub title: String,
    pub contact: Option<String>,
    pub listen: SocketAddr,
    pub network: Network,
    pub account: Account,
    pub esplora_url: String,
    pub confirmations: u32,
    pub data_dir: PathBuf,
    pub max_open_orders: usize,
    pub poll_seconds: u64,
    pub products: Vec<Product>,
}

#[derive(Clone, Debug)]
pub struct Product {
    pub id: String,
    pub name: String,
    pub description: String,
    pub price_sats: u64,
    pub goods: Goods,
}

#[derive(Clone, Debug)]
pub enum Goods {
    File(PathBuf),
    Keys(PathBuf),
}

/// Unique, non-empty lines of a licence key file, in order.
pub fn read_keys(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read keys file {}", path.display()))?;
    let mut seen = HashSet::new();
    Ok(text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && seen.insert(l.to_string()))
        .map(String::from)
        .collect())
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!("cannot read {} (run `satstall init` to create one)", path.display())
        })?;
        let base = path.parent().unwrap_or(Path::new(""));
        Config::parse(&text, base).with_context(|| format!("invalid config {}", path.display()))
    }

    /// Relative paths in the config are relative to `base`, the config's own directory.
    pub fn parse(text: &str, base: &Path) -> Result<Config> {
        ensure!(
            !keys::contains_private_key(text),
            "the file contains an extended PRIVATE key (xprv/zprv/tprv/vprv). satstall never needs \
             one, and it was not stored or printed. Remove it and use the account's public key"
        );
        let text = text.trim_start_matches('\u{feff}');
        let raw: Raw = toml::from_str(text).map_err(|e| {
            // Not the full Display: it quotes the offending line, which may hold a secret.
            let line = e.span().map(|s| 1 + text[..s.start.min(text.len())].matches('\n').count());
            let message = e.message().lines().next().unwrap_or("syntax error");
            anyhow!("{message} (line {})", line.unwrap_or(1))
        })?;
        ensure!(!raw.title.trim().is_empty(), "title is empty");
        ensure!((1..=100).contains(&raw.confirmations), "confirmations must be from 1 to 100");
        ensure!(raw.max_open_orders >= 1, "max_open_orders must be at least 1");
        let min_poll = if raw.network == Network::Regtest { 1 } else { 15 };
        ensure!(raw.poll_seconds >= min_poll, "poll_seconds must be at least {min_poll}");
        let account = Account::parse(&raw.xpub, raw.network)?;
        let contact = raw.contact.filter(|c| !c.trim().is_empty());
        ensure!(
            contact.is_some() || raw.network != Network::Mainnet,
            "contact is required on mainnet: buyers who paid need a way to reach you"
        );
        let url = raw.esplora_url.trim_end_matches('/').to_string();
        ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "esplora_url must start with https:// or http://"
        );
        ensure!(!raw.products.is_empty(), "add at least one [[product]]");

        let mut ids = HashSet::new();
        let mut key_files = HashSet::new();
        let mut products = Vec::new();
        for p in raw.products {
            let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
            ensure!(
                (1..=64).contains(&p.id.len()) && p.id.chars().all(valid),
                "product id {:?} must be 1 to 64 characters: a-z, 0-9 and -",
                p.id
            );
            ensure!(ids.insert(p.id.clone()), "product id {:?} is used twice", p.id);
            ensure!(!p.name.trim().is_empty(), "product {:?} has no name", p.id);
            ensure!(
                (MIN_PRICE..=MAX_PRICE).contains(&p.price_sats),
                "product {:?}: price_sats must be at least {MIN_PRICE} (smaller payments can be \
                 uneconomical to send or spend) and at most 21 million BTC",
                p.id
            );
            let goods = match (p.file, p.keys_file) {
                (Some(f), None) => Goods::File(base.join(f)),
                (None, Some(k)) => Goods::Keys(base.join(k)),
                _ => bail!("product {:?} needs exactly one of file or keys_file", p.id),
            };
            match &goods {
                Goods::File(f) => {
                    ensure!(f.is_file(), "product {:?}: no such file: {}", p.id, f.display())
                }
                Goods::Keys(k) => {
                    read_keys(k).with_context(|| format!("product {:?}", p.id))?;
                    let real = k.canonicalize()?;
                    ensure!(
                        key_files.insert(real),
                        "product {:?}: {} already belongs to another product; the same key \
                         could be sold twice",
                        p.id,
                        k.display()
                    );
                }
            }
            products.push(Product {
                id: p.id,
                name: p.name,
                description: p.description,
                price_sats: p.price_sats,
                goods,
            });
        }
        Ok(Config {
            title: raw.title,
            contact,
            listen: raw.listen,
            network: raw.network,
            account,
            esplora_url: url,
            confirmations: raw.confirmations,
            data_dir: base.join(raw.data_dir),
            max_open_orders: raw.max_open_orders,
            poll_seconds: raw.poll_seconds,
            products,
        })
    }

    pub fn product(&self, id: &str) -> Option<&Product> {
        self.products.iter().find(|p| p.id == id)
    }

    /// Plain HTTP lets anyone on the path forge payments, so it is worth a warning.
    pub fn insecure_explorer(&self) -> bool {
        self.network == Network::Mainnet
            && self.esplora_url.starts_with("http://")
            && !["http://127.0.0.1", "http://localhost", "http://[::1]"]
                .iter()
                .any(|p| self.esplora_url.starts_with(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::tests::{ZPUB, with_version};

    fn text(xpub: &str, product: &str) -> String {
        format!(
            "title='T'\ncontact='me'\nnetwork='mainnet'\nxpub='{xpub}'\nesplora_url='https://x.test/api/'\n{product}"
        )
    }

    fn check(text: &str) -> Result<Config> {
        Config::parse(text, Path::new(env!("CARGO_MANIFEST_DIR")))
    }

    fn error(text: &str) -> String {
        format!("{:#}", check(text).err().expect("must be rejected"))
    }

    const OK: &str = "[[product]]\nid='a'\nname='A'\nprice_sats=1000\nfile='Cargo.toml'\n";

    #[test]
    fn accepts_and_applies_defaults() {
        let c = check(&text(ZPUB, OK)).unwrap();
        assert_eq!(c.listen.to_string(), "127.0.0.1:8402");
        assert_eq!((c.confirmations, c.max_open_orders), (1, 100));
        assert_eq!(c.esplora_url, "https://x.test/api");
    }

    #[test]
    fn rejects_bad_products() {
        for (from, to, want) in [
            ("1000", "999", "at least 1000"),
            ("id='a'", "id='A b'", "a-z"),
            ("Cargo.toml", "missing.zip", "no such file"),
            ("file='Cargo.toml'", "", "exactly one"),
            ("name", "colour='red'\nname", "unknown field"),
        ] {
            let e = error(&text(ZPUB, &OK.replace(from, to)));
            assert!(e.contains(want), "{e}");
        }
        assert!(error(&text(ZPUB, &format!("{OK}{OK}"))).contains("used twice"));
        assert!(error(&text(ZPUB, "")).contains("at least one"));
        let silent = text(ZPUB, OK).replace("contact='me'", "contact=' '");
        assert!(error(&silent).contains("contact is required"));
    }

    #[test]
    fn template_parses_up_to_the_placeholder_key() {
        assert!(error(TEMPLATE).contains("placeholder"));
    }

    #[test]
    fn errors_never_quote_private_keys() {
        let xprv = with_version(ZPUB, 0x0488_ADE4);
        // The second one is also a syntax error.
        for t in [text(&xprv, OK), format!("xpub = {xprv} oops")] {
            let e = error(&t);
            assert!(e.contains("PRIVATE") && !e.contains(&xprv[..12]), "{e}");
        }
        let e = error("xpub = legal winner thank year");
        assert!(!e.contains("winner"), "{e}");
    }
}
