mod escpos;
mod serial;
mod transport;

use axum::{
    extract::{Query, Request},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{sse::{Event, KeepAlive, Sse}, Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::Engine;
use serde_json::{json, Value};

/// Origins allowed to call us: origin of URL= in kiosk.conf, plus BRIDGE_ORIGINS (comma list).
fn allowed_origins() -> Vec<String> {
    let path = std::env::var("KIOSK_CONF").unwrap_or_else(|_| "/etc/kiosk/kiosk.conf".into());
    let mut v: Vec<String> = vec![];
    if let Some(url) = std::fs::read_to_string(path).ok().and_then(|t| {
        t.lines().find_map(|l| l.strip_prefix("URL=").map(|u| u.trim().trim_matches(['"', '\'']).to_string()))
    }) {
        v.push(origin_of(&url));
    }
    // the built-in test page (GET /test) calls us from our own origin
    v.extend(["http://127.0.0.1:9100".to_string(), "http://localhost:9100".to_string()]);
    v.extend(std::env::var("BRIDGE_ORIGINS").unwrap_or_default().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
    v
}

fn origin_of(url: &str) -> String {
    match url.split_once("://") {
        Some(("file", _)) | None => "null".into(), // Chromium sends Origin: null for file://
        Some((scheme, rest)) => format!("{scheme}://{}", rest.split(['/', '?', '#']).next().unwrap_or("")),
    }
}

async fn guard(origins: std::sync::Arc<Vec<String>>, req: Request, next: Next) -> Response {
    let origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(String::from);
    if let Some(o) = &origin {
        if !origins.contains(o) { return StatusCode::FORBIDDEN.into_response(); }
    }
    let mut res = if req.method() == Method::OPTIONS { StatusCode::NO_CONTENT.into_response() } else { next.run(req).await };
    if let Some(o) = origin {
        let h = res.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_str(&o).unwrap());
        h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("content-type"));
        h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("POST, GET, OPTIONS"));
        h.insert("access-control-allow-private-network", HeaderValue::from_static("true")); // Chrome PNA
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    res
}

/// Server-sent events: pushes the printer list right away, then again whenever it changes (USB plug/unplug, BT pairing).
/// A printer that vanishes stays listed for GRACE: the on-board hub of some tablets drops ports for a few seconds at a time
/// and the page would otherwise blink.
async fn events() -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    use std::{collections::HashMap, time::{Duration, Instant}};
    const GRACE: Duration = Duration::from_secs(8);
    type Seen = HashMap<String, (Value, Instant)>;
    let stream = futures_util::stream::unfold((Seen::new(), None::<String>), |(mut seen, last)| async move {
        loop {
            let list = tokio::task::spawn_blocking(transport::list).await.unwrap_or_default();
            let now = Instant::now();
            for p in list {
                let addr = p["address"].as_str().unwrap_or("").to_string();
                // when the device could not be opened the name falls back to "USB vid:pid": keep the real name seen before
                let keep_old = p["name"].as_str().map_or(false, |n| n.starts_with("USB "))
                    && seen.get(&addr).map_or(false, |(o, _)| !o["name"].as_str().unwrap_or("USB ").starts_with("USB "));
                let v = if keep_old { seen[&addr].0.clone() } else { p };
                seen.insert(addr, (v, now));
            }
            seen.retain(|_, (_, t)| now.duration_since(*t) < GRACE);
            let mut out: Vec<(&String, &Value)> = seen.iter().map(|(k, (v, _))| (k, v)).collect();
            out.sort_by(|a, b| a.0.cmp(b.0));
            let json = Value::Array(out.into_iter().map(|(_, v)| v.clone()).collect()).to_string();
            if last.as_deref() != Some(json.as_str()) {
                return Some((Ok(Event::default().event("printers").data(json.clone())), (seen, Some(json))));
            }
            tokio::time::sleep(Duration::from_millis(1500)).await; // ponytail: polls per client; udev/netlink hotplug if it ever matters
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// POST /Serial {method: "list" | "write", args: {port?, baud?, data (base64)}}
fn serial_call(body: &Value) -> Result<Value, String> {
    let args = &body["args"];
    match body["method"].as_str().unwrap_or("") {
        "list" => Ok(json!(serial::list())),
        "write" => {
            let data = base64::engine::general_purpose::STANDARD
                .decode(args["data"].as_str().ok_or("missing data")?).map_err(|e| e.to_string())?;
            serial::open(&serial_path(args["port"].as_str())?, args["baud"].as_u64())?.write(&data)?;
            Ok(json!(data.len()))
        }
        m => Err(format!("unknown method {m}")),
    }
}

fn serial_path(asked: Option<&str>) -> Result<String, String> {
    asked.filter(|s| !s.is_empty()).map(String::from)
        .or_else(|| serial::list().into_iter().next())
        .ok_or("no serial port found (is the adapter plugged?)".into())
}

async fn serial_http(Json(body): Json<Value>) -> impl IntoResponse {
    let r = tokio::task::spawn_blocking(move || serial_call(&body)).await.unwrap_or_else(|e| Err(e.to_string()));
    match r {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))),
    }
}

/// GET /serial/events?port=&baud= : "status" {open, port | error} and "data" (base64) events. Reopens after an unplug.
async fn serial_events(Query(q): Query<std::collections::HashMap<String, String>>) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    use std::time::Duration;
    use tokio::sync::broadcast::{error::RecvError, Receiver};
    let port = q.get("port").cloned();
    let baud = q.get("baud").and_then(|b| b.parse::<u64>().ok());
    let state = (None::<Receiver<Vec<u8>>>, String::new());
    let stream = futures_util::stream::unfold(state, move |(mut rx, mut last_error)| {
        let port = port.clone();
        async move {
            let status = |v: Value| Ok(Event::default().event("status").data(v.to_string()));
            loop {
                if let Some(r) = rx.as_mut() {
                    match r.recv().await {
                        Ok(chunk) if !chunk.is_empty() => {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
                            return Some((Ok(Event::default().event("data").data(b64)), (rx, last_error)));
                        }
                        Err(RecvError::Lagged(_)) => continue,
                        _ => return Some((status(json!({"open": false, "error": "port closed"})), (None, "port closed".into()))),
                    }
                }
                let opened = serial_path(port.as_deref()).and_then(|p| serial::open(&p, baud).map(|h| (p, h)));
                match opened {
                    Ok((p, h)) => return Some((status(json!({"open": true, "port": p})), (Some(h.rx.subscribe()), String::new()))),
                    Err(e) => {
                        if e != last_error {
                            last_error = e.clone();
                            return Some((status(json!({"open": false, "error": e})), (None, last_error)));
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn printer(_: HeaderMap, Json(body): Json<Value>) -> impl IntoResponse {
    let r = tokio::task::spawn_blocking(move || call(&body)).await.unwrap_or_else(|e| Err(e.to_string()));
    match r {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))),
    }
}

fn call(body: &Value) -> Result<Value, String> {
    let args = &body["args"];
    let content = || args["content"].as_str().ok_or("missing content".to_string());
    match body["method"].as_str().unwrap_or("") {
        "get" => Ok(Value::Array(transport::list())),
        "print" | "test" => {
            let addr = args["index"].as_str().ok_or("missing index")?;
            transport::send(addr, &escpos::parse(content()?)?)?;
            Ok(Value::Null)
        }
        "printNetwork" => {
            let host = args["host"].as_str().ok_or("missing host")?;
            let port = args["port"].as_u64().or_else(|| args["port"].as_str()?.parse().ok()).ok_or("bad port")?;
            transport::send_network(host, port as u16, &escpos::parse(content()?)?)?;
            Ok(Value::Null)
        }
        m => Err(format!("unknown method {m}")),
    }
}

/// The Flutter app's own index.html (kept byte-identical in src/), plus the serial console below its buttons.
fn main_page() -> String {
    include_str!("index.html").replacen("</body>", "<h2>Port s\u{e9}rie</h2>\n<iframe src=\"/serial\" style=\"width:100%;height:460px;border:1px solid #999;border-radius:4px\"></iframe>\n</body>", 1)
}

#[tokio::main]
async fn main() {
    let origins = std::sync::Arc::new(allowed_origins());
    eprintln!("allowed origins: {origins:?}");
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/events", get(events))
        .route("/Serial", post(serial_http).options(|| async {}))
        .route("/serial/events", get(serial_events))
        .route("/serial", get(|| async { Html(include_str!("serial.html")) })) // serial console for the ticket kiosk
        // the exact page of the Flutter bridge app (assets/app/index.html); default kiosk URL is http://127.0.0.1:9100/
        .route("/", get(|| async { Html(main_page()) }))
        .route("/test", get(|| async { Html(main_page()) }))
        .route("/Printer", post(printer).options(|| async {}))
        .layer(middleware::from_fn(move |req, next| guard(origins.clone(), req, next)));
    let addr = std::env::var("BRIDGE_ADDR").unwrap_or_else(|_| "127.0.0.1:9100".into());
    axum::serve(tokio::net::TcpListener::bind(&addr).await.unwrap(), app).await.unwrap();
}
