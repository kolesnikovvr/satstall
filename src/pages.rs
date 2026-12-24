use crate::config::{Config, Goods, Product, read_keys};
use crate::store::{Kind, Order, State, Status, now};
use anyhow::{Result, anyhow};
use qrcode::{Color, EcLevel, QrCode};
use std::fmt::Write;

/// Smallest payment most wallets will send.
const DUST: u64 = 546;

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn btc(sats: u64) -> String {
    format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000)
}

fn grouped(sats: u64) -> String {
    let digits = sats.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn page(config: &Config, title: &str, refresh: Option<u64>, body: &str) -> String {
    let refresh = refresh
        .map(|s| format!("<meta http-equiv=\"refresh\" content=\"{s}\">\n"))
        .unwrap_or_default();
    let shop = esc(&config.title);
    let title = if title.is_empty() { shop.clone() } else { format!("{} - {shop}", esc(title)) };
    let network = match config.network.genesis() {
        Some(_) if config.network.name() == "mainnet" => String::new(),
        _ => format!(
            "<p class=\"testnet\">Test shop on {}. Coins here have no value.</p>",
            config.network.name()
        ),
    };
    let contact =
        config.contact.as_ref().map(|c| format!("<p>Seller: {}</p>", esc(c))).unwrap_or_default();
    format!(
        "<!doctype html>
<html lang=\"en\">
<head>
<meta charset=\"utf-8\">
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">
<meta name=\"color-scheme\" content=\"light dark\">
{refresh}<title>{title}</title>
<link rel=\"stylesheet\" href=\"/style.css\">
</head>
<body>
<header><div class=\"awning\"></div><a class=\"sign\" href=\"/\">{shop}</a></header>
<main>
{network}{body}
</main>
<footer>{contact}<p>Paid in bitcoin, straight to the seller.</p></footer>
</body>
</html>
"
    )
}

pub fn message(config: &Config, title: &str, text: &str) -> String {
    let body = format!(
        "<h1>{}</h1>\n<p class=\"lead\">{}</p>\n<p><a href=\"/\">Back to the shop</a></p>",
        esc(title),
        esc(text)
    );
    page(config, title, None, &body)
}

/// `paused` explains why nothing can be bought right now.
pub fn shop(config: &Config, state: &State, paused: Option<&str>) -> String {
    let notice =
        paused.map(|why| format!("<p class=\"alert\">{}</p>\n", esc(why))).unwrap_or_default();
    let mut items = String::new();
    for p in &config.products {
        let _ = write!(
            items,
            "<li>\n<div class=\"what\"><h2>{}</h2><p>{}</p></div>\n\
             <div class=\"deal\"><p class=\"tag\"><b>{}</b> sats</p>{}</div>\n</li>\n",
            esc(&p.name),
            esc(&p.description),
            grouped(p.price_sats),
            offer(p, state, paused.is_some())
        );
    }
    page(config, "", None, &format!("{notice}<ul class=\"shelf\">\n{items}</ul>"))
}

fn offer(product: &Product, state: &State, paused: bool) -> String {
    let available = match &product.goods {
        Goods::File(_) => true,
        Goods::Keys(path) => read_keys(path).is_ok_and(|k| state.stock(&product.id, &k, now()) > 0),
    };
    if !available {
        return "<p class=\"gone\">Sold out</p>".into();
    }
    if paused {
        return "<p class=\"gone\">Paused</p>".into();
    }
    format!(
        "<form method=\"post\" action=\"/buy/{}\"><button aria-label=\"Buy {}\">Buy</button></form>",
        esc(&product.id),
        esc(&product.name)
    )
}

/// Black modules on an explicit white plate, so it scans in dark mode too.
fn qr(text: &str) -> Result<String> {
    let code = QrCode::with_error_correction_level(text, EcLevel::M)
        .map_err(|e| anyhow!("QR code: {e}"))?;
    let width = code.width();
    let mut path = String::new();
    for (i, color) in code.to_colors().into_iter().enumerate() {
        if color == Color::Dark {
            let _ = write!(path, "M{} {}h1v1h-1z", i % width + 4, i / width + 4);
        }
    }
    let size = width + 8;
    Ok(format!(
        "<svg class=\"qr\" role=\"img\" aria-label=\"Payment QR code\" viewBox=\"0 0 {size} {size}\" \
         shape-rendering=\"crispEdges\"><rect width=\"{size}\" height=\"{size}\" fill=\"#fff\"/>\
         <path d=\"{path}\" fill=\"#000\"/></svg>"
    ))
}

fn steps(done: usize) -> String {
    let mut out = String::from("<ol class=\"steps\">");
    for (i, name) in ["Pay", "Confirm", "Collect"].iter().enumerate() {
        let class = if i < done {
            " class=\"done\""
        } else if i == done {
            " class=\"now\" aria-current=\"step\""
        } else {
            ""
        };
        let _ = write!(out, "<li{class}>{name}</li>");
    }
    out + "</ol>"
}

fn pay_box(order: &Order, sats: u64) -> Result<String> {
    let amount = btc(sats);
    let uri = format!("bitcoin:{}?amount={amount}", order.address);
    Ok(format!(
        "<section class=\"pay\">\n<div>\n\
         <h2>Amount</h2>\n<p><code class=\"amount\">{amount}</code> BTC</p>\
         <p class=\"quiet\">{} sats, plus your wallet's network fee</p>\n\
         <h2>Address</h2>\n<p><code>{}</code></p>\n\
         <p><a class=\"button\" href=\"{}\">Open in wallet</a></p>\n\
         <p class=\"quiet\">Tap the amount or the address to select it for copying.</p>\n\
         </div>\n<div class=\"scan\">{}</div>\n</section>",
        grouped(sats),
        esc(&order.address),
        esc(&uri),
        qr(&uri)?
    ))
}

fn ago(seconds: u64) -> String {
    let (n, unit) = match seconds {
        0..120 => (seconds, "second"),
        120..7200 => (seconds / 60, "minute"),
        7200..172_800 => (seconds / 3600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// `stalled` is the number of seconds without a successful check, if that is too many.
pub fn order(config: &Config, order: &Order, stalled: Option<u64>) -> Result<String> {
    let needed = match config.confirmations {
        1 => "1 confirmation".to_string(),
        n => format!("{n} confirmations"),
    };
    let goods = match order.kind {
        Kind::File => "file",
        Kind::Key => "key",
    };
    let each = if config.confirmations == 1 { "" } else { " each" };
    let after = format!(
        "After you pay, wait for {needed}: usually 10 to 60 minutes{each} when the network is \
         normal, longer if the fee is low. Then your {goods} appears here."
    );
    let watching = "This page updates by itself.";
    let mut refresh = Some(config.poll_seconds.clamp(5, 60));
    let (title, done, text, content) = match order.status() {
        Status::Waiting => (
            "Waiting for your payment".to_string(),
            0,
            format!("Send exactly this amount in one payment. {after} {watching}"),
            pay_box(order, order.price_sats)?,
        ),
        Status::Underpaid { remaining } => {
            let ask = remaining.max(DUST);
            let note = if ask > remaining {
                format!(
                    " Wallets cannot send less than about {DUST} sats, so that is the amount below."
                )
            } else {
                String::new()
            };
            (
                format!("{} sats still to pay", grouped(remaining)),
                0,
                format!(
                    "{} of {} sats arrived. Send the rest to the same address.{note} {after} \
                     {watching}",
                    grouped(order.funds.total()),
                    grouped(order.price_sats)
                ),
                pay_box(order, ask)?,
            )
        }
        Status::Mempool => (
            "Payment seen, not in a block yet".to_string(),
            1,
            format!(
                "There is nothing more to send. The shop waits for {needed}. A block takes about \
                 ten minutes on average, and longer when the network is busy. {watching}"
            ),
            String::new(),
        ),
        Status::Confirming => (
            format!("Confirming: {} of {}", order.funds.depth, config.confirmations),
            1,
            format!(
                "Your payment is in a block. There is nothing more to send. The shop waits for \
                 {needed}. {watching}"
            ),
            String::new(),
        ),
        Status::Paid => {
            let link = format!("/order/{}/download", esc(&order.token));
            match (order.kind, &order.key) {
                (Kind::File, _) => {
                    refresh = None;
                    (
                        "Paid. Your file is ready".to_string(),
                        3,
                        "You can come back to this page to download it again.".to_string(),
                        format!("<p><a class=\"button\" href=\"{link}\">Download the file</a></p>"),
                    )
                }
                (Kind::Key, Some(key)) => {
                    refresh = None;
                    (
                        "Paid. Here is your key".to_string(),
                        3,
                        "Tap the key to select it for copying.".to_string(),
                        format!(
                            "<p class=\"key\"><code>{}</code></p>\n\
                             <p><a class=\"button\" href=\"{link}\">Save as a text file</a></p>",
                            esc(key)
                        ),
                    )
                }
                (Kind::Key, None) => (
                    "Paid, key pending, contact seller".to_string(),
                    2,
                    "Your payment is confirmed, but the shop has no key to hand out right now. \
                     Send the seller your order link. The key appears here as soon as they add \
                     one."
                        .to_string(),
                    config
                        .contact
                        .as_ref()
                        .map(|c| format!("<p><b>Seller:</b> {}</p>", esc(c)))
                        .unwrap_or_default(),
                ),
            }
        }
    };
    let alert = stalled
        .map(|s| {
            format!(
                "<p class=\"alert\">This order has not been checked for payments for at \
                 least {}. The shop keeps trying. <b>If you have already paid, do not pay \
                 again.</b> Your payment will be found when checking works again.</p>\n",
                ago(s)
            )
        })
        .unwrap_or_default();
    let note = "<p class=\"note\"><b>Bookmark this page.</b> Its link is your receipt and the \
                only way back to your order. Anyone who has it can open the order.</p>";
    let (above, below) = if order.paid_at.is_none() { (note, "") } else { ("", note) };
    let body = format!(
        "<p class=\"item\">{} <span>{} sats</span></p>\n<h1>{}</h1>\n{}\n{alert}\
         <p class=\"lead\">{}</p>\n{above}\n{content}\n{below}",
        esc(&order.product_name),
        grouped(order.price_sats),
        esc(&title),
        steps(done),
        esc(&text),
    );
    Ok(page(config, &title, refresh, &body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_and_escaping() {
        assert_eq!(btc(123_456_789), "1.23456789");
        assert_eq!(btc(1000), "0.00001000");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(100), "100");
        assert_eq!((ago(119), ago(180)), ("119 seconds".into(), "3 minutes".into()));
        assert_eq!((ago(7200), ago(172_800)), ("2 hours".into(), "2 days".into()));
        assert_eq!(esc("<a href='\"&\"'>"), "&lt;a href=&#39;&quot;&amp;&quot;&#39;&gt;");
    }
}
