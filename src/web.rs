use crate::App;
use crate::config::Goods;
use crate::pages;
use crate::store::{Kind, Refusal, now};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use std::sync::Arc;
use tokio::task::block_in_place;
use tokio_util::io::ReaderStream;

type Shared = State<Arc<App>>;

const CSP: &str = "default-src 'none'; style-src 'self'; form-action 'self'; base-uri 'none'; \
                   frame-ancestors 'none'";

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(shop))
        .route("/style.css", get(style))
        .route("/buy/{id}", post(buy))
        .route("/order/{token}", get(order))
        .route("/order/{token}/download", get(download))
        .fallback(async || StatusCode::NOT_FOUND)
        .with_state(app.clone())
        .layer(from_fn(move |request, next| finish(app.clone(), request, next)))
}

/// Security headers on every response, and readable pages for bare error codes.
async fn finish(app: Arc<App>, request: Request, next: Next) -> Response {
    let private = request.uri().path().starts_with("/order/");
    let mut response = next.run(request).await;
    let status = response.status();
    if (status.is_client_error() || status.is_server_error())
        && !response.headers().contains_key(header::CONTENT_TYPE)
    {
        let (title, text) = match status {
            StatusCode::NOT_FOUND => {
                ("Nothing here", "Check the link. An order link has to be copied in full.")
            }
            StatusCode::METHOD_NOT_ALLOWED => {
                ("Start from the shop", "Choose an item there and press Buy.")
            }
            _ => (
                "Something broke in the shop",
                "Nothing was charged by this page. If you have already paid, keep your order \
                 link and try again in a few minutes.",
            ),
        };
        response = message(&app, status, title, text);
    }
    let headers = response.headers_mut();
    let mut set = |name: HeaderName, value| headers.insert(name, HeaderValue::from_static(value));
    set(header::CONTENT_SECURITY_POLICY, CSP);
    set(header::REFERRER_POLICY, "no-referrer");
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if private {
        set(header::CACHE_CONTROL, "no-store");
        set(HeaderName::from_static("x-robots-tag"), "noindex");
    }
    response
}

fn message(app: &App, status: StatusCode, title: &str, text: &str) -> Response {
    (status, Html(pages::message(&app.config, title, text))).into_response()
}

fn failed(context: &str, error: &anyhow::Error) -> StatusCode {
    eprintln!("{context}: {error:#}");
    StatusCode::INTERNAL_SERVER_ERROR
}

async fn style() -> impl IntoResponse {
    let headers =
        [(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "max-age=300")];
    (headers, include_str!("style.css"))
}

async fn shop(State(app): Shared) -> Html<String> {
    let viewed = app.recently_viewed();
    Html(block_in_place(|| {
        let state = app.store.read();
        pages::shop(&app.config, &state, app.paused(&state, &viewed))
    }))
}

async fn buy(
    State(app): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    // Other websites must not be able to open orders through a visitor's browser.
    if headers.get("sec-fetch-site").is_some_and(|v| v == "cross-site") {
        return Ok(message(
            &app,
            StatusCode::FORBIDDEN,
            "Start from the shop",
            "Orders can only be opened from this shop's own page.",
        ));
    }
    let product = app.config.product(&id).ok_or(StatusCode::NOT_FOUND)?;
    let viewed = app.recently_viewed();
    let paused = app.paused(&app.store.read(), &viewed);
    let busy = |text| message(&app, StatusCode::SERVICE_UNAVAILABLE, "No new orders now", text);
    if let Some(why) = paused {
        return Ok(busy(why));
    }
    let create = || app.store.update(|s| s.create_order(&app.config, product, now(), &viewed));
    let result = match block_in_place(create) {
        Ok(result) => result,
        Err(e) => {
            eprintln!("new order: {e:#}");
            return Ok(message(
                &app,
                StatusCode::SERVICE_UNAVAILABLE,
                "The order was not created",
                "The shop could not save it, so there is nothing to pay. Go back and try again \
                 in a minute.",
            ));
        }
    };
    Ok(match result {
        Ok(order) => {
            let to = format!("/order/{}", order.token);
            (StatusCode::SEE_OTHER, [(header::LOCATION, to)]).into_response()
        }
        Err(Refusal::SoldOut) => message(
            &app,
            StatusCode::CONFLICT,
            "Sold out for now",
            "No licence keys are left, or the last ones are held for buyers who are paying. \
             No order was created. Try again in an hour.",
        ),
        // Another buyer took the last place a moment ago.
        Err(Refusal::Busy) => busy("The last free place was just taken. Try again later."),
    })
}

async fn order(State(app): Shared, Path(token): Path<String>) -> Result<Html<String>, StatusCode> {
    let find = || app.store.read().order(&token).cloned();
    let mut order = find().ok_or(StatusCode::NOT_FOUND)?;
    app.viewed(&token);
    let time = now();
    if order.paid_at.is_none() && !order.watched(time) {
        let rearm = || {
            app.store.update(|s| {
                s.rearm(&token, time);
                Ok(())
            })
        };
        // The buyer still gets the page; its next refresh tries again.
        if let Err(e) = block_in_place(rearm) {
            eprintln!("resume order #{}: {e:#}", order.index);
        }
        order = find().ok_or(StatusCode::NOT_FOUND)?;
    }
    pages::order(&app.config, &order, app.stalled(&order))
        .map(Html)
        .map_err(|e| failed("order page", &e))
}

async fn download(State(app): Shared, Path(token): Path<String>) -> Result<Response, StatusCode> {
    let order = app.store.read().order(&token).cloned().ok_or(StatusCode::NOT_FOUND)?;
    if order.paid_at.is_none() {
        return Ok(message(
            &app,
            StatusCode::PAYMENT_REQUIRED,
            "Not paid yet",
            "The download opens once the payment is confirmed. Return to your order page to \
             follow it.",
        ));
    }
    let pending = |text| message(&app, StatusCode::SERVICE_UNAVAILABLE, "Paid, not ready", text);
    if order.kind == Kind::Key {
        let Some(key) = order.key else {
            return Ok(pending(
                "Your payment is confirmed, but the key is pending. Contact the seller and send \
                 them your order link.",
            ));
        };
        return Ok(attachment(
            &format!("{}-key.txt", order.product_id),
            "text/plain; charset=utf-8",
            Body::from(format!("{key}\n")),
        ));
    }
    let path = match app.config.product(&order.product_id).map(|p| &p.goods) {
        Some(Goods::File(path)) => path,
        _ => {
            return Ok(pending(
                "Your payment is confirmed, but this item is no longer in the shop. Contact the \
                 seller and send them your order link.",
            ));
        }
    };
    let open = async {
        let file = tokio::fs::File::open(path).await?;
        let size = file.metadata().await?.len();
        std::io::Result::Ok((file, size))
    };
    let (file, size) =
        open.await.map_err(|e| failed(&format!("cannot read {}", path.display()), &e.into()))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let body = Body::from_stream(ReaderStream::with_capacity(file, 64 * 1024));
    let mut response = attachment(&name, "application/octet-stream", body);
    response.headers_mut().insert(header::CONTENT_LENGTH, size.into());
    Ok(response)
}

fn attachment(name: &str, kind: &'static str, body: Body) -> Response {
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static(kind)),
        (header::CONTENT_DISPOSITION, disposition(name)),
    ];
    (headers, body).into_response()
}

/// ASCII fallback plus the RFC 5987 form for everything else.
fn disposition(name: &str) -> HeaderValue {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._- ".contains(c);
    let ascii: String = name.chars().map(|c| if plain(c) { c } else { '_' }).collect();
    let mut encoded = String::new();
    for &b in name.as_bytes() {
        if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    HeaderValue::try_from(format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"))
        .expect("only ASCII characters")
}

#[cfg(test)]
mod tests {
    #[test]
    fn disposition_is_safe() {
        let value = super::disposition("a\"\r\nü.zip");
        assert_eq!(
            value.to_str().unwrap(),
            "attachment; filename=\"a____.zip\"; filename*=UTF-8''a%22%0D%0A%C3%BC.zip"
        );
    }
}
