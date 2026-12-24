//! Runs the real binary against a fake Esplora server, from purchase to download.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// The published BIP84 test vector account, re-encoded with test network version bytes.
const TPUB: &str = "tpubDCxX2sYFS5bDkSe5GKKYHjBW7tgyN1R3UchpLJvdbf54ohxeGRtd8MbDUe1cguVHe4vnK68DsuD5MXjxi9EXx16rb9EnNsaF5KT99CinaJz";
const TIP: u32 = 200;

#[derive(Clone, Copy)]
enum Chain {
    Empty,
    Mempool(u64),
    Block(u64, u32),
    Down,
    Garbage,
    Slow,
}

/// What the fake explorer answers: one state for every address, with exceptions.
struct World {
    all: Chain,
    only: HashMap<String, Chain>,
    genesis: &'static str,
}

const SIGNET: &str = "00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6";

fn world(all: Chain) -> Arc<Mutex<World>> {
    Arc::new(Mutex::new(World { all, only: HashMap::new(), genesis: SIGNET }))
}

/// Answers address queries with one transaction as described by the shared `World`.
fn fake_esplora(world: Arc<Mutex<World>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap_or(0) > 2 {
                header.clear();
            }
            let path = line.split(' ').nth(1).unwrap_or("");
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let tx = |sats: u64, status: String| {
                let address = path.split('/').nth(2).unwrap_or("");
                format!(
                    r#"[{{"txid":"{:064x}","vout":[{{"scriptpubkey_address":"bcrt1qother","value":99999999}},{{"scriptpubkey_address":"{address}","value":{sats}}}],"status":{status}}}]"#,
                    1
                )
            };
            let (chain, genesis) = {
                let w = world.lock().unwrap();
                let address = path.split('/').nth(2).unwrap_or("");
                (w.only.get(address).copied().unwrap_or(w.all), w.genesis)
            };
            if matches!(chain, Chain::Slow) && path.starts_with("/address") {
                std::thread::sleep(Duration::from_millis(500));
            }
            let (code, body) = match (path, chain) {
                (_, Chain::Down) => (500, "oops".to_string()),
                ("/blocks/tip/height", _) => (200, TIP.to_string()),
                (_, Chain::Garbage) => (200, "<html>maintenance</html>".to_string()),
                ("/block-height/0", _) => (200, genesis.to_string()),
                (_, Chain::Empty | Chain::Slow) => (200, "[]".to_string()),
                (_, Chain::Mempool(sats)) => (200, tx(sats, r#"{"confirmed":false}"#.into())),
                (_, Chain::Block(sats, height)) => (
                    200,
                    tx(
                        sats,
                        format!(
                            r#"{{"confirmed":true,"block_height":{height},"block_time":{now}}}"#
                        ),
                    ),
                ),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

struct Shop {
    child: Child,
    url: String,
}

impl Shop {
    fn start(config: &Path) -> Shop {
        let mut child = Command::new(env!("CARGO_BIN_EXE_satstall"))
            .args(["serve", "--config"])
            .arg(config)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let url = line.trim().rsplit(' ').next().unwrap().to_string();
        assert!(url.starts_with("http://"), "did not start: {line}");
        Shop { child, url }
    }

    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .into()
    }

    fn get(&self, path: &str) -> (u16, String, ureq::http::HeaderMap) {
        let mut r = Shop::agent().get(format!("{}{path}", self.url)).call().unwrap();
        let mut body = String::new();
        r.body_mut().as_reader().read_to_string(&mut body).unwrap();
        (r.status().as_u16(), body, r.headers().clone())
    }

    /// Status code and the Location header, if any.
    fn buy(&self, id: &str) -> (u16, String) {
        let r = Shop::agent().post(format!("{}/buy/{id}", self.url)).send_empty().unwrap();
        let to = r.headers().get("location").map(|v| v.to_str().unwrap().to_string());
        (r.status().as_u16(), to.unwrap_or_default())
    }

    fn wait(&self, path: &str, text: &str) -> String {
        let start = Instant::now();
        loop {
            let body = self.get(path).1;
            if body.contains(text) {
                return body;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "no {text:?} in {body}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Shop {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn address(page: &str) -> String {
    let start = page.find("<code>bcrt1q").or(page.find("<code>tb1q")).expect("address on page") + 6;
    page[start..].split('<').next().unwrap().to_string()
}

fn setup(name: &str, esplora: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("satstall-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.zip"), "the product").unwrap();
    std::fs::write(dir.join("keys.txt"), "KEY-1\n").unwrap();
    let config = dir.join("satstall.toml");
    std::fs::write(
        &config,
        format!(
            "title = 'Fish & <b>chips</b>'\nlisten = '127.0.0.1:0'\nnetwork = 'regtest'\n\
             xpub = '{TPUB}'\nesplora_url = '{esplora}'\nconfirmations = 2\npoll_seconds = 1\n\
             [[product]]\nid = 'app'\nname = 'App'\nprice_sats = 5000\nfile = 'app.zip'\n\
             [[product]]\nid = 'key'\nname = 'Key'\nprice_sats = 5000\nkeys_file = 'keys.txt'\n"
        ),
    )
    .unwrap();
    (dir, config)
}

#[test]
fn from_purchase_to_download() {
    let world = world(Chain::Empty);
    let set = |c| world.lock().unwrap().all = c;
    let (dir, config) = setup("full", &fake_esplora(world.clone()));
    let shop = Shop::start(&config);

    let (code, home, headers) = shop.get("/");
    assert_eq!(code, 200);
    assert!(home.contains("Fish &amp; &lt;b&gt;chips") && !home.contains("<b>chips"));
    assert!(headers["content-security-policy"].to_str().unwrap().contains("default-src 'none'"));
    assert_eq!(headers["referrer-policy"], "no-referrer");
    assert_eq!(shop.buy("nope").0, 404);
    assert_eq!(shop.get("/order/0123").0, 404);

    // The file product walks through every state.
    let (code, order) = shop.buy("app");
    assert_eq!(code, 303);
    let (_, page, headers) = shop.get(&order);
    assert_eq!(headers["cache-control"], "no-store");
    assert!(page.contains("Waiting for your payment") && page.contains("0.00005000"));
    assert!(page.contains("<svg") && page.contains("http-equiv=\"refresh\""));
    let download = format!("{order}/download");
    assert_eq!(shop.get(&download).0, 402);

    set(Chain::Mempool(2000));
    assert!(shop.wait(&order, "3,000 sats still to pay").contains("0.00003000"));
    set(Chain::Mempool(5000));
    shop.wait(&order, "Payment seen");
    set(Chain::Block(5000, TIP));
    shop.wait(&order, "Confirming: 1 of 2");
    for broken in [Chain::Down, Chain::Garbage] {
        set(broken);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(shop.get(&order).1.contains("Confirming: 1 of 2"));
    }
    assert_eq!(shop.get(&download).0, 402);
    set(Chain::Block(5000, TIP - 1));
    shop.wait(&order, "Your file is ready");
    let (code, body, headers) = shop.get(&download);
    assert_eq!((code, body.as_str()), (200, "the product"));
    assert!(headers["content-disposition"].to_str().unwrap().starts_with("attachment"));

    // The last key is held for its buyer, then sold.
    set(Chain::Empty);
    let (code, order2) = shop.buy("key");
    assert_eq!(code, 303);
    let first = address(&page);
    let second = address(&shop.get(&order2).1);
    assert_ne!(first, second);
    assert_eq!(shop.buy("key").0, 409);
    // Take the key away before payment: the buyer must see an explicit pending state.
    std::fs::write(dir.join("keys.txt"), "").unwrap();
    set(Chain::Block(5000, 10));
    shop.wait(&order2, "Paid, key pending, contact seller");
    std::fs::write(dir.join("keys.txt"), "KEY-1\n").unwrap();
    shop.wait(&order2, "KEY-1");
    assert_eq!(shop.get(&format!("{order2}/download")).1, "KEY-1\n");
    assert_eq!(shop.buy("key").0, 409);

    // A second instance on the same data is refused; a restart keeps everything.
    let second = Command::new(env!("CARGO_BIN_EXE_satstall"))
        .args(["serve", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("already using"));
    drop(shop);
    let shop = Shop::start(&config);
    assert!(shop.get(&order2).1.contains("KEY-1"));
    assert_eq!(shop.get(&download).1, "the product");
    let third = address(&shop.get(&shop.buy("app").1).1);
    assert!(third != first && third != address_of(&dir, 1));
}

fn address_of(dir: &Path, index: usize) -> String {
    let state = std::fs::read_to_string(dir.join("data/state.json")).unwrap();
    let state: serde_json::Value = serde_json::from_str(&state).unwrap();
    state["orders"][index]["address"].as_str().unwrap().to_string()
}

fn edit(config: &Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(config).unwrap();
    assert!(text.contains(from));
    std::fs::write(config, text.replace(from, to)).unwrap();
}

/// Review finding 1: one address that always fails must not hide later payments.
#[test]
fn a_failing_address_does_not_block_others() {
    let world = world(Chain::Empty);
    let (_, config) = setup("starve", &fake_esplora(world.clone()));
    let shop = Shop::start(&config);
    let (bad, good) = (shop.buy("app").1, shop.buy("app").1);
    let (bad_address, good_address) = (address(&shop.get(&bad).1), address(&shop.get(&good).1));
    {
        let mut w = world.lock().unwrap();
        w.only.insert(bad_address, Chain::Down);
        w.only.insert(good_address, Chain::Block(5000, 10));
    }
    shop.wait(&good, "Your file is ready");
    // The buyer of the failing order is told that checking has stalled.
    shop.wait(&bad, "do not pay again");
}

/// Review finding 2: a full shop explains itself instead of offering dead buttons.
#[test]
fn a_full_shop_offers_no_buy_buttons() {
    let (_, config) = setup("busy", &fake_esplora(world(Chain::Empty)));
    edit(&config, "poll_seconds", "max_open_orders = 1\npoll_seconds");
    let shop = Shop::start(&config);
    assert!(shop.get("/").1.contains("<button"));
    assert_eq!(shop.buy("app").0, 303);
    let home = shop.get("/").1;
    assert!(!home.contains("<button") && home.contains("takes no new ones"));
    assert_eq!(shop.buy("app").0, 503);
}

/// Review finding 3: a key in stock is never reported as pending, and one product's
/// unreadable key file does not hold up another product.
#[test]
fn keys_arrive_together_with_the_payment() {
    let world = world(Chain::Slow);
    let (dir, config) = setup("keys", &fake_esplora(world.clone()));
    std::fs::write(dir.join("broken.txt"), "B-1\n").unwrap();
    edit(
        &config,
        "[[product]]\nid = 'app'",
        "[[product]]\nid = 'broken'\nname = 'B'\nprice_sats = 5000\nkeys_file = 'broken.txt'\n\
         [[product]]\nid = 'app'",
    );
    let shop = Shop::start(&config);
    let pay = |order: &str| {
        let address = address(&shop.get(order).1);
        world.lock().unwrap().only.insert(address, Chain::Block(5000, 10));
    };
    let key = shop.buy("key").1;
    let broken = shop.buy("broken").1;
    // Slow orders after it keep the round going long after the payment is seen.
    for _ in 0..6 {
        shop.buy("app");
    }
    pay(&key);
    let start = Instant::now();
    loop {
        let page = shop.get(&key).1;
        assert!(!page.contains("key pending"), "key was in stock");
        if page.contains("KEY-1") {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(50));
    }

    std::fs::write(dir.join("keys.txt"), "KEY-1\nKEY-2\n").unwrap();
    let late = shop.buy("key").1;
    std::fs::write(dir.join("keys.txt"), "KEY-1\n").unwrap();
    std::fs::remove_file(dir.join("broken.txt")).unwrap();
    pay(&broken);
    pay(&late);
    shop.wait(&broken, "key pending");
    shop.wait(&late, "key pending");
    std::fs::write(dir.join("keys.txt"), "KEY-1\nKEY-2\n").unwrap();
    shop.wait(&late, "KEY-2");
}

/// Review finding 6: an explorer outage at startup only pauses new orders.
#[test]
fn starts_without_the_explorer_but_refuses_the_wrong_chain() {
    let world = world(Chain::Empty);
    let (_, config) = setup("outage", &fake_esplora(world.clone()));
    edit(&config, "'regtest'", "'signet'");
    edit(&config, "poll_seconds = 1", "poll_seconds = 15");
    let shop = Shop::start(&config);
    let order = shop.buy("app").1;
    drop(shop);

    world.lock().unwrap().all = Chain::Down;
    let shop = Shop::start(&config);
    assert!(shop.get(&order).1.contains("Waiting for your payment"));
    assert_eq!(shop.buy("app").0, 503);
    assert!(!shop.get("/").1.contains("<button"));
    world.lock().unwrap().all = Chain::Block(5000, 10);
    shop.wait(&order, "Your file is ready");
    assert_eq!(shop.buy("app").0, 303);
    drop(shop);

    // Wrong chain at startup, and wrong chain found out later: both end the process.
    let serve = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_satstall"));
        command.args(["serve", "--config"]).arg(&config);
        command.output().unwrap()
    };
    world.lock().unwrap().genesis =
        "1111111111111111111111111111111111111111111111111111111111111111";
    assert!(String::from_utf8_lossy(&serve().stderr).contains("not on signet"));
    world.lock().unwrap().all = Chain::Down;
    let recover = world.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        recover.lock().unwrap().all = Chain::Empty;
    });
    let output = serve();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("is serving"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("not on signet"));
}

/// 0.1.1: a state file that cannot be replaced gives a clear page and no address.
#[cfg(windows)]
#[test]
fn an_unsaved_order_shows_no_address() {
    use std::os::windows::fs::OpenOptionsExt;
    let (dir, config) = setup("held", &fake_esplora(world(Chain::Empty)));
    let shop = Shop::start(&config);
    let state = dir.join("data/state.json");
    let held = std::fs::OpenOptions::new().read(true).share_mode(3).open(state).unwrap();
    let mut r = Shop::agent().post(format!("{}/buy/app", shop.url)).send_empty().unwrap();
    let page = r.body_mut().read_to_string().unwrap();
    assert_eq!(r.status().as_u16(), 503);
    assert!(page.contains("nothing to pay") && !page.contains("bcrt1q"), "{page}");
    drop(held);
    assert_eq!(shop.buy("app").0, 303);
}
