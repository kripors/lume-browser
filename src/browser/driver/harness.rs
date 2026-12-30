//! Debug-only JSON-lines harness (D-10 layer 2). Present only in debug
//! builds (`#[cfg(debug_assertions)]` on the module) and only active
//! when `LUME_DRIVER_HARNESS=1`. One JSON command line in, one envelope
//! line out, flushed per line. Verbs: `snapshot`, `eval`.
//!
//! Also serves `tests/fixtures/` on two loopback ports so cross-origin
//! (port A parent -> port B embed) scenarios are deterministic in
//! WKWebView. Ports are reported on stderr; stdout stays pure protocol.

use std::io::{BufRead, Write};
use std::net::TcpListener;
use std::path::PathBuf;

use serde_json::json;

use super::js::JsPageDriver;
use super::{DriverError, PageDriver, RefId, ScrollTarget, WaitCondition};

/// Parse a wait condition from the wire shapes: `"loaded"`,
/// `{"loaded":true}`, `{"text_present":"..."}`, `{"ref_present":"e1"}`,
/// or `{"kind":"text_present","value":"..."}` / `{"kind":"loaded"}`.
fn parse_condition(req: &serde_json::Value) -> Option<WaitCondition> {
    let c = req.get("condition")?;
    if let Some(s) = c.as_str() {
        return if s == "loaded" {
            Some(WaitCondition::Loaded)
        } else {
            None
        };
    }
    if let Some(obj) = c.as_object() {
        if let Some(kind) = obj.get("kind").and_then(|v| v.as_str()) {
            return match kind {
                "loaded" => Some(WaitCondition::Loaded),
                "text_present" => obj
                    .get("value")
                    .and_then(|v| v.as_str())
                    .map(|s| WaitCondition::TextPresent(s.to_string())),
                "ref_present" => obj
                    .get("value")
                    .and_then(|v| v.as_str())
                    .map(|s| WaitCondition::RefPresent(RefId(s.to_string()))),
                _ => None,
            };
        }
        if obj.contains_key("loaded") {
            return Some(WaitCondition::Loaded);
        }
        if let Some(s) = obj.get("text_present").and_then(|v| v.as_str()) {
            return Some(WaitCondition::TextPresent(s.to_string()));
        }
        if let Some(s) = obj.get("ref_present").and_then(|v| v.as_str()) {
            return Some(WaitCondition::RefPresent(RefId(s.to_string())));
        }
    }
    None
}

pub fn harness_enabled() -> bool {
    cfg!(debug_assertions) && std::env::var("LUME_DRIVER_HARNESS").ok().as_deref() == Some("1")
}

fn error_line(e: &DriverError) -> String {
    json!({"ok": false, "error": {"code": e.code(), "message": e.to_string()}}).to_string()
}

pub fn run_harness(driver: JsPageDriver) {
    serve_fixtures();
    let stdin = std::io::stdin();
    // Not locked: the log writes there too and would block the main thread.
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let req: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    json!({"ok":false,"error":{"code":"js_error","message":e.to_string()}})
                );
                let _ = stdout.flush();
                continue;
            }
        };
        let verb = req.get("verb").and_then(|v| v.as_str()).unwrap_or("");
        let tab = req
            .get("tab")
            .and_then(|v| v.as_u64())
            .map(super::super::tabs::TabId);
        let out = match (verb, tab) {
            ("open_tab", _) => match driver.open_tab() {
                Ok(id) => json!({"ok": true, "value": {"tab": id.0}}).to_string(),
                Err(e) => error_line(&e),
            },
            ("activate_tab", Some(tab)) => match driver.activate_tab(tab) {
                Ok(()) => json!({"ok": true, "value": {"activated": tab.0}}).to_string(),
                Err(e) => error_line(&e),
            },
            ("zoom", Some(tab)) => {
                let pct = req.get("percent").and_then(|v| v.as_f64()).unwrap_or(100.0);
                match driver.set_zoom(tab, pct) {
                    Ok(()) => json!({"ok": true, "value": {"zoom": pct}}).to_string(),
                    Err(e) => error_line(&e),
                }
            }
            ("snapshot", Some(tab)) => match driver.snapshot(tab) {
                Ok(snap) => json!({"ok": true, "value": snap}).to_string(),
                Err(e) => error_line(&e),
            },
            ("click", Some(tab)) => {
                let r = RefId(req.get("ref").and_then(|v| v.as_str()).unwrap_or("").into());
                let trusted = req.get("trusted").and_then(|v| v.as_bool()).unwrap_or(false);
                match driver.click(tab, &r, trusted) {
                    Ok(out) => json!({"ok": true, "value": out}).to_string(),
                    Err(e) => error_line(&e),
                }
            }
            ("fill", Some(tab)) => {
                let r = RefId(req.get("ref").and_then(|v| v.as_str()).unwrap_or("").into());
                let value = req.get("value").and_then(|v| v.as_str()).unwrap_or("");
                let trusted = req.get("trusted").and_then(|v| v.as_bool()).unwrap_or(false);
                match driver.fill(tab, &r, value, trusted) {
                    Ok(out) => json!({"ok": true, "value": out}).to_string(),
                    Err(e) => error_line(&e),
                }
            }
            ("scroll", Some(tab)) => {
                match req.get("target").cloned().map(serde_json::from_value::<ScrollTarget>) {
                    Some(Ok(target)) => match driver.scroll(tab, target) {
                        Ok(out) => json!({"ok": true, "value": out}).to_string(),
                        Err(e) => error_line(&e),
                    },
                    _ => json!({"ok":false,"error":{"code":"js_error","message":"scroll: bad target"}}).to_string(),
                }
            }
            ("navigate", Some(tab)) => {
                let url = req.get("url").and_then(|v| v.as_str()).unwrap_or("");
                match driver.navigate(tab, url) {
                    Ok(out) => json!({"ok": true, "value": out}).to_string(),
                    Err(e) => error_line(&e),
                }
            }
            ("back", Some(tab)) => match driver.back(tab) {
                Ok(out) => json!({"ok": true, "value": out}).to_string(),
                Err(e) => error_line(&e),
            },
            ("forward", Some(tab)) => match driver.forward(tab) {
                Ok(out) => json!({"ok": true, "value": out}).to_string(),
                Err(e) => error_line(&e),
            }
            ("wait", Some(tab)) => match parse_condition(&req) {
                Some(cond) => {
                    let timeout = req
                        .get("timeout_ms")
                        .and_then(|v| v.as_u64())
                        .map(std::time::Duration::from_millis)
                        .unwrap_or(std::time::Duration::ZERO);
                    match driver.wait(tab, cond, timeout) {
                        Ok(()) => json!({"ok": true, "value": {"waited": true}}).to_string(),
                        Err(e) => error_line(&e),
                    }
                }
                None => {
                    "{\"ok\":false,\"error\":{\"code\":\"js_error\",\"message\":\"wait: bad condition\"}}"
                        .to_string()
                }
            },
            ("extract", Some(tab)) => {
                let max_chars = req.get("max_chars").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                match driver.extract(
                    tab,
                    super::ExtractLimits { max_chars },
                ) {
                    Ok(out) => json!({"ok": true, "value": out}).to_string(),
                    Err(e) => error_line(&e),
                }
            }
            ("eval", Some(tab)) => {
                let script = req.get("script").and_then(|v| v.as_str()).unwrap_or("");
                match driver.evaluate(tab, script) {
                    Ok(body) => json!({"ok": true, "value": body}).to_string(),
                    Err(e) => error_line(&e),
                }
            }
            // Page-world evaluation (debug repros only): `eval` above
            // runs in the isolated driver world and cannot observe
            // page globals; this one can.
            ("eval_page", Some(tab)) => {
                let script = req.get("script").and_then(|v| v.as_str()).unwrap_or("");
                match driver.evaluate_page(tab, script) {
                    Ok(body) => json!({"ok": true, "value": body}).to_string(),
                    Err(e) => error_line(&e),
                }
            }
            _ => json!({"ok":false,"error":{"code":"js_error","message":"unknown verb or missing tab"}}).to_string(),
        };
        if writeln!(stdout, "{out}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}

fn fixtures_dir() -> PathBuf {
    if let Ok(d) = std::env::var("LUME_FIXTURES_DIR") {
        return PathBuf::from(d);
    }
    PathBuf::from("tests/fixtures")
}

fn serve_fixtures() {
    // Bind both first so each port can substitute the peer's token
    // (`__LUME_PORT_A__` / `__LUME_PORT_B__`) into served fixture HTML.
    let mut listeners = Vec::new();
    for label in ["A", "B"] {
        match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => {
                let port = l.local_addr().map(|a| a.port()).unwrap_or(0);
                eprintln!("LUME_FIXTURE_PORT_{label}={port}");
                listeners.push((label, port, l));
            }
            Err(e) => eprintln!("lume harness fixtures[{label}]: {e}"),
        }
    }
    let ports: Vec<u16> = listeners.iter().map(|(_, p, _)| *p).collect();
    for (_label, _port, listener) in listeners.into_iter() {
        let (port_a, port_b) = (
            ports.first().copied().unwrap_or(0),
            ports.get(1).copied().unwrap_or(0),
        );
        let dir = fixtures_dir();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let dir = dir.clone();
                std::thread::spawn(move || serve_one(&mut s, &dir, port_a, port_b));
            }
        });
    }
}

fn serve_one(s: &mut std::net::TcpStream, dir: &std::path::Path, port_a: u16, port_b: u16) {
    use std::io::Read;
    let mut buf = [0u8; 4096];
    let n = s.read(&mut buf).unwrap_or(0);
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .trim_start_matches('/');
    // Basename-only .html fixtures: no traversal, no other content.
    let name = path.rsplit('/').next().unwrap_or("");
    let _ = path;
    let mut respond = |status: &str, body: &[u8]| {
        let _ = write!(
            s,
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = s.write_all(body);
        let _ = s.flush();
    };
    if !name.ends_with(".html") || name.contains("..") {
        respond("404 Not Found", b"not found");
        return;
    }
    match std::fs::read(dir.join(name)) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes)
                .replace("__LUME_PORT_A__", &port_a.to_string())
                .replace("__LUME_PORT_B__", &port_b.to_string());
            respond("200 OK", text.as_bytes());
        }
        Err(_) => respond("404 Not Found", b"not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_condition_wire_shapes_parse() {
        let parse = |c: serde_json::Value| parse_condition(&json!({ "condition": c }));
        assert!(matches!(
            parse(json!("loaded")),
            Some(WaitCondition::Loaded)
        ));
        assert!(parse(json!("text_present")).is_none());
        assert!(parse(json!({"loaded": true})).is_some_and(|c| matches!(c, WaitCondition::Loaded)));
        assert!(matches!(
            parse(json!({"text_present": "Late"})),
            Some(WaitCondition::TextPresent(s)) if s == "Late"
        ));
        assert!(matches!(
            parse(json!({"ref_present": "e4"})),
            Some(WaitCondition::RefPresent(r)) if r.0 == "e4"
        ));
        assert!(matches!(
            parse(json!({"kind": "loaded"})),
            Some(WaitCondition::Loaded)
        ));
        assert!(matches!(
            parse(json!({"kind": "text_present", "value": "x"})),
            Some(WaitCondition::TextPresent(s)) if s == "x"
        ));
        assert!(matches!(
            parse(json!({"kind": "ref_present", "value": "e2"})),
            Some(WaitCondition::RefPresent(r)) if r.0 == "e2"
        ));
        assert!(parse(json!({"kind": "bogus"})).is_none());
        assert!(parse(json!({"kind": "text_present"})).is_none());
        assert!(parse_condition(&json!({})).is_none());
    }

    #[test]
    fn error_line_carries_stable_code_and_message() {
        let line = error_line(&DriverError::StaleRef);
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"]["code"], "stale_ref");
        assert_eq!(v["error"]["message"], "stale ref");
        let v2: serde_json::Value =
            serde_json::from_str(&error_line(&DriverError::TabNotVisible)).unwrap();
        assert_eq!(v2["error"]["code"], "tab_not_visible");
    }
}
