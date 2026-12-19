//! Robust HTTP/2 rustls signaling client (bypasses official Skydive.exe's Schannel/libcurl 8.9.1 bug).
//! Also exports shared IPv4/proxy resilient HTTP helpers for OAuth refresh and quota checks.

use crate::core::{auth::CodexAuth, logx, proxy};
use serde_json::{json, Value};
use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const SIGNALING_URL: &str = "https://chatgpt.com/realtime/sd";

pub struct SignalingAnswer {
    pub sdp: String,
    pub session_id: Option<String>,
}

#[derive(Clone, Debug)]
pub enum SignalingError {
    AuthExpired(String),
    RateLimited(String),
    Other(String),
}

impl SignalingError {
    pub fn message(&self) -> &str {
        match self {
            Self::AuthExpired(s) | Self::RateLimited(s) | Self::Other(s) => s,
        }
    }
}

pub type RoutePlan = (&'static str, Option<String>, f32, u64, bool);

pub fn build_route_plan(proxy_override: Option<&str>) -> Vec<RoutePlan> {
    if let Some(ov) = proxy_override.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if ov.eq_ignore_ascii_case("direct") || ov.eq_ignore_ascii_case("none") {
            return vec![
                ("override:direct-v4", None, 4.0, 10, false),
                ("override:direct-v4-h1", None, 5.0, 15, true),
            ];
        }
        let url = if ov.contains("://") {
            ov.to_string()
        } else {
            format!("http://{}", ov)
        };
        return vec![
            ("override:proxy", Some(url.clone()), 4.0, 12, false),
            ("override:proxy-h1", Some(url), 5.0, 15, true),
            ("direct-v4-fallback", None, 4.0, 10, false),
        ];
    }

    let detected = proxy::detect_proxy();
    if let Some(px) = &detected {
        let live = proxy_is_reachable(&px.url);
        logx::info(
            "HTTP",
            &format!(
                "Detected proxy {} ({}, tcp_reachable={})",
                px.url, px.source, live
            ),
        );
        if live {
            return vec![
                ("direct-v4", None, 3.5, 9, false),
                (px.source, Some(px.url.clone()), 4.0, 12, false),
                ("proxy-h1-fallback", Some(px.url.clone()), 5.0, 15, true),
            ];
        }
        return vec![
            ("direct-v4", None, 4.0, 10, false),
            ("direct-v4-h1", None, 5.0, 15, true),
        ];
    }

    vec![
        ("direct-v4-1", None, 4.0, 10, false),
        ("direct-v4-2", None, 5.0, 12, false),
        ("direct-v4-h1", None, 5.0, 15, true),
    ]
}

pub fn build_http_client(
    proxy_url: Option<&str>,
    connect_secs: f32,
    total_secs: u64,
    http1_only: bool,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(total_secs))
        .connect_timeout(Duration::from_secs_f32(connect_secs))
        .pool_idle_timeout(Duration::from_secs(30));

    if http1_only {
        builder = builder.http1_only();
    }

    if let Some(p) = proxy_url {
        let px = reqwest::Proxy::all(p).map_err(|e| format!("Invalid proxy URL '{}': {}", p, e))?;
        builder = builder.proxy(px);
    } else {
        // Force IPv4 on direct connections to avoid IPv6 blackhole stalls with Fake-IP TUN adapters
        builder = builder
            .no_proxy()
            .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }

    builder
        .build()
        .map_err(|e| format!("Failed building rustls HTTP client: {}", e))
}

pub fn proxy_is_reachable(proxy_url: &str) -> bool {
    let stripped = proxy_url
        .split("://")
        .nth(1)
        .unwrap_or(proxy_url)
        .split('/')
        .next()
        .unwrap_or("");
    let host_port = stripped.rsplit('@').next().unwrap_or(stripped);
    if let Ok(mut addrs) = host_port.to_socket_addrs() {
        if let Some(addr) = addrs.next() {
            return TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok();
        }
    }
    false
}

pub fn format_error_chain(err: &dyn Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !parts.last().map(|p| p == &s).unwrap_or(false) {
            parts.push(s);
        }
        cur = src.source();
    }
    parts.join(" -> ")
}

pub fn build_bootstrap_payload(
    prompt: &str,
    offer_sdp: &str,
    model: &str,
    reasoning: &str,
) -> Value {
    let input = if prompt.trim().is_empty() {
        json!([])
    } else {
        json!([{
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": prompt }]
        }])
    };

    json!({
        "session": {
            "type": "skydive",
            "model": model,
            "frame_telemetry": true,
            "input": input,
            "computer": {
                "platform": "windows",
                "inspect": true,
                "reasoning_effort": reasoning,
                "command_extensions": ["confirm"],
                "previews": ["label_text"],
                "keyboard": {
                    "keys": [
                        "alt", "backspace", "ctrl", "delete", "down", "end",
                        "enter", "escape", "home", "left", "pagedown", "pageup",
                        "right", "shift", "space", "tab", "up", "win"
                    ]
                },
                "drawing": { "supported": ["canvas", "ink"] },
                "timing": {
                    "sleep_mode": "elapsed_credit",
                    "client_monotonic": true,
                    "client_action_freshness": true
                }
            }
        },
        "transport": {
            "type": "webrtc",
            "dcid": 0,
            "sdp": offer_sdp,
            "instant_connect": true
        }
    })
}

pub async fn exchange_offer(
    auth: &CodexAuth,
    prompt: &str,
    offer_sdp: &str,
    model: &str,
    reasoning: &str,
    proxy_override: Option<&str>,
) -> Result<SignalingAnswer, SignalingError> {
    let payload = build_bootstrap_payload(prompt, offer_sdp, model, reasoning);
    let routes = build_route_plan(proxy_override);

    let t0 = Instant::now();
    let mut last_err = String::new();

    for (idx, (label, px_url, conn_s, tot_s, h1_only)) in routes.into_iter().enumerate() {
        let client = match build_http_client(px_url.as_deref(), conn_s, tot_s, h1_only) {
            Ok(c) => c,
            Err(e) => {
                last_err = e;
                continue;
            }
        };

        let mut req = client
            .post(SIGNALING_URL)
            .header("Authorization", format!("Bearer {}", auth.access_token))
            .header("Content-Type", "application/json")
            .header(
                "User-Agent",
                "Skydive/1.0 (Windows 10.0.26100) SkydiveEvents/1",
            )
            .json(&payload);

        if let Some(acct) = &auth.account_id {
            req = req.header("ChatGPT-Account-ID", acct);
        }

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let ver = format!("{:?}", resp.version());
                let body = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    let parsed: Value = serde_json::from_str(&body).map_err(|e| {
                        SignalingError::Other(format!("Invalid signaling JSON response: {}", e))
                    })?;
                    let sdp = parsed
                        .get("transport")
                        .and_then(|t| t.get("sdp"))
                        .and_then(|s| s.as_str())
                        .ok_or_else(|| {
                            SignalingError::Other(
                                "Signaling response missing transport.sdp".to_string(),
                            )
                        })?
                        .to_string();
                    let session_id = parsed
                        .get("session")
                        .and_then(|s| s.get("id"))
                        .and_then(|i| i.as_str())
                        .map(|s| s.to_string());
                    let elapsed_ms = t0.elapsed().as_millis();
                    logx::info(
                        "HTTP",
                        &format!(
                            "POST /realtime/sd -> HTTP {} ({}, route={}, {} ms)",
                            status.as_u16(),
                            ver,
                            label,
                            elapsed_ms
                        ),
                    );
                    return Ok(SignalingAnswer { sdp, session_id });
                }

                let code = status.as_u16();
                let detail = extract_error_message(&body);
                logx::warn(
                    "HTTP",
                    &format!("Attempt {} ({}) HTTP {}: {}", idx + 1, label, code, detail),
                );
                if code == 401 {
                    return Err(SignalingError::AuthExpired(format!(
                        "Auth expired (HTTP 401): {}",
                        detail
                    )));
                }
                if code == 429 {
                    return Err(SignalingError::RateLimited(format!(
                        "Rate limited (HTTP 429): {}",
                        detail
                    )));
                }
                if matches!(code, 400 | 403 | 404 | 422) {
                    return Err(SignalingError::Other(match code {
                        403 => format!("Access denied (HTTP 403): {}", detail),
                        _ => format!("HTTP {}: {}", code, detail),
                    }));
                }
                last_err = format!("HTTP {}: {}", code, detail);
            }
            Err(e) => {
                let chain = format_error_chain(&e);
                logx::warn(
                    "HTTP",
                    &format!("Attempt {} ({}) failed: {}", idx + 1, label, chain),
                );
                last_err = format!("Network error ({}): {}", label, chain);
            }
        }
        tokio::time::sleep(Duration::from_millis(250 * (idx as u64 + 1))).await;
    }

    Err(SignalingError::Other(last_err))
}

pub fn extract_error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(m) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return m.to_string();
        }
        if let Some(m) = v.get("error_description").and_then(|m| m.as_str()) {
            return m.to_string();
        }
        if let Some(m) = v.get("detail").and_then(|m| m.as_str()) {
            return m.to_string();
        }
    }
    body.chars().take(160).collect()
}
