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

/// Display mode (desktop <-> kiosk). Only the bridge's OWN page may ask: a remote site shown in the kiosk must not be able to
/// leave it (the desktop session has passwordless sudo). The switch runs a moment later so this answer reaches the page first.
fn own_origin(h: &HeaderMap) -> bool {
    let port = std::env::var("BRIDGE_ADDR").ok().and_then(|a| a.rsplit(':').next().map(String::from)).unwrap_or_else(|| "9100".into());
    h.get(header::ORIGIN).and_then(|v| v.to_str().ok())
        .is_some_and(|o| o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}"))
}

fn current_mode() -> String {
    let bin = std::env::var("BRIDGE_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into());
    let active = std::process::Command::new(bin).args(["is-active", "kiosk.target"]).output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "active").unwrap_or(false);
    (if active { "kiosk" } else { "desktop" }).into()
}

fn mode_call(body: &Value) -> Result<Value, String> {
    match body["method"].as_str().unwrap_or("") {
        "get" => Ok(json!({"mode": current_mode()})),
        "set" => {
            let want = body["args"]["mode"].as_str().unwrap_or("");
            if want != "kiosk" && want != "desktop" { return Err("mode must be \"kiosk\" or \"desktop\"".into()); }
            if current_mode() == want { return Ok(json!({"mode": want, "changing": false})); }
            let bin = std::env::var("BRIDGE_MODE_BIN").unwrap_or_else(|_| "/usr/local/sbin/mode".into());
            let target = want.to_string();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(1200));
                match std::process::Command::new(&bin).args([target.as_str(), "--now"]).status() {
                    Ok(st) if st.success() => {}
                    Ok(st) => eprintln!("mode {target}: {st}"),
                    Err(e) => eprintln!("mode {target}: {e}"),
                }
            });
            Ok(json!({"mode": want, "changing": true}))
        }
        m => Err(format!("unknown method {m}")),
    }
}

async fn mode_http(headers: HeaderMap, Json(body): Json<Value>) -> impl IntoResponse {
    if !own_origin(&headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "only the bridge's own page may change the mode"})));
    }
    match tokio::task::spawn_blocking(move || mode_call(&body)).await.unwrap_or_else(|e| Err(e.to_string())) {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))),
    }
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
    let extra = format!("<h2>Port s\u{e9}rie</h2>\n<iframe src=\"/serial\" style=\"width:100%;height:460px;border:1px solid #999;border-radius:4px\"></iframe>\n{MODE_SNIPPET}\n");
    include_str!("index.html").replacen("</body>", &format!("{extra}</body>"), 1)
}

/// Button to switch desktop <-> kiosk (talks to POST /Mode on the same origin).
const MODE_SNIPPET: &str = r#"<h2>Mode d'affichage</h2>
<p id="modeinfo">...</p>
<button id="modebtn" style="padding:12px;font-weight:bold;font-size:14px" disabled>...</button>
<script>
(function () {
  var info = document.getElementById("modeinfo"), btn = document.getElementById("modebtn"), cur = null;
  function post(method, args) {
    return fetch("/Mode", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ method: method, args: args || {} }) })
      .then(function (r) { return r.json().then(function (j) { if (!r.ok) throw new Error(j.error || r.statusText); return j; }); });
  }
  function show(m) {
    cur = m; var k = m === "kiosk";
    info.textContent = "Mode actuel : " + (k ? "kiosque (plein écran)" : "bureau (XFCE)");
    btn.textContent = k ? "Passer en mode bureau" : "Passer en mode kiosque"; btn.disabled = false;
  }
  post("get").then(function (j) { show(j.mode); }).catch(function (e) { info.textContent = "Mode indisponible : " + e.message; });
  btn.onclick = function () {
    var next = cur === "kiosk" ? "desktop" : "kiosk";
    if (!confirm("Passer en mode " + (next === "kiosk" ? "kiosque" : "bureau") + " ? L'écran va se relancer et ce choix reste après un redémarrage.")) return;
    btn.disabled = true; info.textContent = "Changement en cours... l'écran va se relancer.";
    post("set", { mode: next }).catch(function (e) { info.textContent = "Erreur : " + e.message; btn.disabled = false; });
  };
})();
</script>"#;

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
        .route("/Mode", post(mode_http).options(|| async {}))
        .layer(middleware::from_fn(move |req, next| guard(origins.clone(), req, next)));
    let addr = std::env::var("BRIDGE_ADDR").unwrap_or_else(|_| "127.0.0.1:9100".into());
    axum::serve(tokio::net::TcpListener::bind(&addr).await.unwrap(), app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    fn with_origin(o: &str) -> HeaderMap { let mut h = HeaderMap::new(); h.insert(header::ORIGIN, o.parse().unwrap()); h }

    #[test]
    fn only_the_bridges_own_page_may_switch_mode() {
        assert!(own_origin(&with_origin("http://127.0.0.1:9100")));
        assert!(own_origin(&with_origin("http://localhost:9100")));
        for bad in ["https://totelepep.mu", "http://127.0.0.1:9101", "null", "http://evil.example"] { assert!(!own_origin(&with_origin(bad)), "{bad}"); }
        assert!(!own_origin(&HeaderMap::new()), "no Origin header must be refused");
    }

    #[test]
    fn mode_values_are_validated() {
        assert!(mode_call(&json!({"method":"set","args":{"mode":"reboot"}})).is_err());
        assert!(mode_call(&json!({"method":"set","args":{}})).is_err());
        assert!(mode_call(&json!({"method":"nope"})).is_err());
    }

    #[test]
    fn page_keeps_the_flutter_html_and_adds_the_button() {
        let p = main_page();
        assert!(p.contains("DEVICE INTERFACE") && p.contains("id=\"modebtn\"") && p.contains("src=\"/serial\""));
        assert_eq!(p.matches("</body>").count(), 1);
    }
}
