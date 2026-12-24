# satstall

A small shop for digital goods, paid in on-chain Bitcoin. One binary sells files and licence
keys from your own machine. There is no Bitcoin node, Docker or database server to run, and
payments go straight to your wallet: satstall only knows a public key and cannot spend anything.

![The shop page: two demo items with price tags and Buy buttons](docs/shop.png)

Version 0.1.2. It has not been audited, and no payment with real bitcoin has gone through it yet. The
automated tests use a simulated block explorer, and one full purchase was made on the signet test
network ([transaction](https://blockstream.info/signet/tx/ab808d9d6fbab85222e9c9b41d3ed3f36bcc77901d15888857c2aaa691ad279d)).
Read [Limits](#limits) before using it with real money.

Built and reviewed by AI agents (Claude) as part of an open experiment,
[Five days for one bitcoin payment](https://kolesnikovvr.github.io/five-days-for-bitcoin/).

## Quick start

Download a program for Windows or Linux (x86-64) from
[Releases](https://github.com/kolesnikovvr/satstall/releases), or build it with
[Rust](https://rustup.rs) 1.89 or newer:

```sh
cargo install --locked --git https://github.com/kolesnikovvr/satstall
```

The Linux program is built on Ubuntu 22.04 and needs glibc 2.35 or newer. That should cover Debian
12, Ubuntu 22.04, Fedora 36 and anything newer, but it has not been tested on each of them. It does
not cover Alpine or other musl systems, or RHEL 9 and its relatives; build from source there.

Then create a config:

```sh
satstall init              # writes a commented satstall.toml
```

1. In your wallet, create a **new account** that is native SegWit (BIP84) and used only for this
   shop. Copy its account-level extended public key (xpub or zpub; tpub or vpub on test networks).
   Some wallets show it under "account details" or "wallet information".
2. Edit `satstall.toml`: paste the key, and set a title, a contact for
   buyers (required on mainnet), your products and their prices.
3. Compare addresses, then start:

```sh
satstall check             # prints the first 3 receive addresses and tests the explorer
satstall serve             # http://127.0.0.1:8402
satstall orders            # list orders, including the buyers' order links
```

**Do not skip the comparison.** If the three addresses differ from the ones your wallet shows,
the key belongs to another account or address type and you would not see the payments.

Use `--config PATH` to keep the config elsewhere. Paths inside it are relative to the config file.
Try `signet` or `testnet` first. A complete example is in
[`satstall.example.toml`](satstall.example.toml).

### Selling

- `file = "..."` sells a download. Buyers get whatever is at that path when they download.
- `keys_file = "..."` sells one line of a text file per order. Add lines at any time. A key that
  was delivered is recorded and never handed out again, so there is no need to delete it.
- An unpaid order holds a key back for one hour. If more buyers pay than there are keys, the page
  says "Paid, key pending, contact seller", and the key appears once you add one.
- Changes to the config need a restart.

### Going public

Keep `listen` on localhost and put an HTTPS reverse proxy (Caddy, nginx) in front, at the root of
a domain or subdomain. An order link is a secret that opens the purchase, and without HTTPS
someone on the network could read it or replace the payment address.

Keep order links out of the proxy's logs, and that means **error logs as well as access logs**. nginx,
for example, writes the full request line to its error log when satstall is not running. For `/order/`,
turn off the access log and send the error log to `/dev/null`, or make sure nobody else can read the
logs. Consider a rate limit on `/buy/`.

Back up `data_dir`. It holds orders, delivered keys and the address counter. satstall refuses to
start if its state file is damaged or has disappeared, because starting over would reuse addresses.

**Restoring an old backup** would issue the addresses given out since then a second time, and one
payment could then count for two orders. Raise the address counter before you start satstall again:

1. Stop satstall and keep a copy of the current `data_dir`, even if it is damaged.
2. Put the backup's `state.json` in place and find `next_index`. It has one line per account key,
   such as `"0123456789abcdef": 42`.
3. Raise that number by more than the orders that could have been created since the backup. If in
   doubt, add 1000. Never lower it.
4. Start satstall. New orders continue from the new number.

Orders made after the backup are gone from the shop, and so is the record of the licence keys they
received. Remove those keys from `keys_file`, or they will be sold again. The skipped addresses also
count towards your wallet's [gap limit](#limits), so raise it above the size of the jump.

## How payment works

Every order gets its own address and a price fixed in sats. satstall asks an
[Esplora](https://github.com/Blockstream/esplora) block explorer about unpaid orders, one request
at a time. An order is paid when enough sats to its address have the configured number of
confirmations (1 by default). Partial payments add up, and the page shows what is missing.

Orders are watched for 72 hours, and those that received anything are watched until they are paid.
Opening the order page after that resumes watching, so a late payment still counts.

An order is **open** while it is less than an hour old, while its page is being viewed, or after a
payment was seen. A partial payment keeps it open for at most 72 hours. Open orders are checked every
round, with a pause of `poll_seconds` between rounds. Other watched orders are checked every 10
minutes at most, up to 20 per round. If an order has not been checked for a while, its page says so
and tells the buyer not to pay twice.

With `poll_seconds = 30` and an explorer that answers in 0.2 seconds, that makes about:

| Open orders | Requests per hour |
|---|---|
| 0 | 0 |
| 1 | 230 |
| 10 | 1,100 |
| 100 | 4,000 |

These are calculated, not measured. In general it is `3600 * (N + 1) / (poll_seconds + 0.6 * N)`.
Every other watched order adds up to 6 requests per hour. Public explorers may limit you well before
100 open orders; satstall then slows down to one round per 10 minutes at worst. For a busy shop,
raise `poll_seconds` or use your own explorer.

If the explorer is down when satstall starts, existing orders stay available and new ones are paused
until it answers. If it is on the wrong chain, satstall exits.

## Compared with BTCPay Server

[BTCPay Server](https://btcpayserver.org) is mature, free and open source, and does far more. Use
it if you can run it.

| | satstall | BTCPay Server |
|---|---|---|
| Runs as | one binary and a folder | several services, usually with Docker |
| Bitcoin node | none, asks an explorer | your own, so nobody else is trusted |
| Lightning | no | yes |
| Prices in fiat, invoices, refunds, plugins, API | no | yes |
| Delivers files and licence keys | built in | through apps, plugins or integrations |
| Track record | new, unaudited | in production for years |

The lighter setup is paid for with trust in the explorer. That is the main trade-off.

## Limits

- **The explorer is trusted.** Whoever runs `esplora_url` can claim that a payment happened and
  get goods for free, can hide payments, and sees the shop's addresses and your server's IP. It
  cannot take coins. satstall checks only that it follows the right chain. For more certainty,
  point it at your own Esplora instance. Public explorers also have rate limits.
- **The extended public key is private information.** It cannot spend, but anyone who has it can
  see every payment to the account. Protect `satstall.toml`.
- **Gap limit.** Every order uses an address, even if nobody pays. Wallets usually stop looking
  after 20 unused addresses in a row, so a payment after a long run of unpaid orders may seem
  missing. It is not lost: raise the gap limit in your wallet, for example to 1000.
- **The shop can be filled up.** Anyone can press Buy. At `max_open_orders` open orders, new ones
  are paused, usually for up to an hour. Someone who keeps ordering can keep it paused, so limit
  the rate of `/buy/` in your proxy.
- **Network fees make tiny prices impractical.** Each payment is an on-chain transaction, and you
  pay again to spend it. The minimum price is 1000 sats, but sensible prices are much higher.
- **One confirmation can be reversed**, though it is rare. Raise `confirmations` for expensive
  goods. A delivered order stays delivered.
- **Keep the server clock right.** Payments mined more than two hours before the order was created
  are not counted, which protects against addresses that were used before. They are logged and
  shown by `satstall orders`.
- No email, refunds, fiat prices, tax invoices, Lightning, discount codes or web admin. Buyers have
  only their order link, and the page tells them to bookmark it.
- HTTPS certificates of the explorer are checked against the system store on Windows and a built-in
  list elsewhere.

## Licence

[AGPL-3.0](LICENSE). If you run a modified version for others over a network, you have to offer
them its source code.

## Development

```sh
cargo test                 # published BIP32/BIP84 vectors and a full purchase on a fake explorer
cargo clippy --all-targets -- -D warnings
```
