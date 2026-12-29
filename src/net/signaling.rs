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
                ("direct-v4", None, 4.0, 12, false),
                (px.source, Some(px.url.clone()), 10.0, 20, false),
                ("proxy-h1-fallback", Some(px.url.clone()), 12.0, 25, true),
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

pub fn normalize_signaling_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Custom WebRTC signaling URL is empty".to_string());
    }
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{}", trimmed)
    };
    if with_scheme.ends_with("/realtime/sd") {
        Ok(with_scheme)
    } else {
        Ok(format!("{}/realtime/sd", with_scheme))
    }
}

static LAST_KNOWN_SRFLX: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<Ipv4Addr, (Ipv4Addr, u16)>>,
> = std::sync::OnceLock::new();

fn parse_stun_mapped_ipv4(buf: &[u8]) -> Option<(Ipv4Addr, u16)> {
    if buf.len() < 20 {
        return None;
    }
    let mut off = 20usize;
    let mut fallback_mapped: Option<(Ipv4Addr, u16)> = None;
    while off + 4 <= buf.len() {
        let at = u16::from_be_bytes([buf[off], buf[off + 1]]);
        let al = u16::from_be_bytes([buf[off + 2], buf[off + 3]]) as usize;
        if off + 4 + al > buf.len() {
            break;
        }
        let val = &buf[off + 4..off + 4 + al];
        if at == 0x0020 && al >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]) ^ 0x2112;
            let raw_ip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]) ^ 0x2112_A442;
            return Some((Ipv4Addr::from(raw_ip), port));
        } else if at == 0x0001 && al >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            fallback_mapped = Some((ip, port));
        }
        off += 4 + ((al + 3) & !3);
    }
    fallback_mapped
}

fn build_stun_binding_req(seed: u64) -> [u8; 20] {
    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
    req[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        ^ (seed as u128);
    req[8..20].copy_from_slice(&nanos.to_le_bytes()[0..12]);
    req
}

/// Discover real public UDP `srflx` IPv4 endpoints across all local host interfaces advertised in
/// `offer_sdp` so remote TURN servers (RFC 5766 `CreatePermission`) authorize every egress path
/// (including split-tunnel physical NICs alongside Clash `dns-hijack: any:53` Fake-IP TUN adapters).
fn enrich_offer_with_udp_srflx(offer_sdp: &str) -> String {
    use std::collections::{HashMap, HashSet};
    use std::net::UdpSocket;

    // Pure literal IPv4 STUN endpoints (immune to Clash TUN `any:53` Fake-IP DNS hijacking!).
    // Fired simultaneously in a parallel UDP burst so whichever responds first (~18-40ms in CN) wins.
    const LITERAL_STUN_TARGETS: &[&str] = &[
        "106.12.251.193:3478", // Bilibili CN STUN (~18ms direct)
        "180.76.162.88:3478",  // Bilibili CN STUN 2
        "111.206.174.2:3478",  // Xiaomi CN STUN (~38ms direct)
        "111.206.174.3:3478",  // Xiaomi CN STUN 2
        "162.159.207.0:3478",  // Cloudflare Anycast STUN
        "141.101.90.1:3478",   // Cloudflare Anycast TURN/STUN
        "74.125.250.129:19302",// Google Anycast STUN
    ];

    let mut host_ips: Vec<Ipv4Addr> = Vec::new();
    for line in offer_sdp.lines() {
        let l = line.trim();
        if l.starts_with("a=candidate:") && l.contains(" udp ") && l.contains(" typ host") {
            let parts: Vec<&str> = l.split_whitespace().collect();
            if parts.len() >= 6 {
                if let Ok(ip) = parts[4].parse::<Ipv4Addr>() {
                    if !ip.is_loopback() && !host_ips.contains(&ip) {
                        host_ips.push(ip);
                    }
                }
            }
        }
    }
    if host_ips.is_empty() {
        host_ips.push(Ipv4Addr::UNSPECIFIED);
    }

    let mut handles = Vec::new();
    for (idx_ip, &local_ip) in host_ips.iter().enumerate() {
        // 1. Simultaneous literal-IPv4 STUN burst on every interface (always bypasses Fake-IP DNS)
        let seed = ((idx_ip as u64) + 1) * 0x9E37_79B9;
        handles.push(std::thread::spawn(
            move || -> Option<(Ipv4Addr, u16, Ipv4Addr)> {
                let sock = UdpSocket::bind((local_ip, 0)).ok()?;
                let _ = sock.set_write_timeout(Some(Duration::from_millis(150)));
                let _ = sock.set_read_timeout(Some(Duration::from_millis(280)));
                let req = build_stun_binding_req(seed);
                for round in 0..2 {
                    for &target in LITERAL_STUN_TARGETS {
                        let _ = sock.send_to(&req, target);
                    }
                    let deadline = Instant::now()
                        + Duration::from_millis(if round == 0 { 280 } else { 360 });
                    let mut buf = [0u8; 512];
                    while Instant::now() < deadline {
                        match sock.recv_from(&mut buf) {
                            Ok((n, _)) => {
                                if let Some((pub_ip, pub_port)) = parse_stun_mapped_ipv4(&buf[..n])
                                {
                                    if !pub_ip.is_private()
                                        && !pub_ip.is_loopback()
                                        && pub_ip.octets()[0..2] != [198, 18]
                                    {
                                        return Some((pub_ip, pub_port, local_ip));
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
                None
            },
        ));

        // 2. On Clash Fake-IP TUN (198.18.0.0/15) or unspecified, ALSO probe via hostname so proxy UDP egress is discovered too
        let oct = local_ip.octets();
        if oct[0] == 198 && (oct[1] == 18 || oct[1] == 19) || local_ip.is_unspecified() {
            let seed2 = seed ^ 0x517C_C1B7;
            handles.push(std::thread::spawn(
                move || -> Option<(Ipv4Addr, u16, Ipv4Addr)> {
                    let sock = UdpSocket::bind((local_ip, 0)).ok()?;
                    let _ = sock.set_write_timeout(Some(Duration::from_millis(200)));
                    let _ = sock.set_read_timeout(Some(Duration::from_millis(450)));
                    let req = build_stun_binding_req(seed2);
                    if sock.send_to(&req, "stun.cloudflare.com:3478").is_ok() {
                        let mut buf = [0u8; 512];
                        if let Ok((n, _)) = sock.recv_from(&mut buf) {
                            if let Some((pub_ip, pub_port)) = parse_stun_mapped_ipv4(&buf[..n]) {
                                if !pub_ip.is_private()
                                    && !pub_ip.is_loopback()
                                    && pub_ip.octets()[0..2] != [198, 18]
                                {
                                    return Some((pub_ip, pub_port, local_ip));
                                }
                            }
                        }
                    }
                    None
                },
            ));
        }
    }

    let cache_lock = LAST_KNOWN_SRFLX.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut discovered_per_loc: HashMap<Ipv4Addr, Vec<(Ipv4Addr, u16)>> = HashMap::new();

    for h in handles {
        if let Ok(Some((pub_ip, pub_port, loc_ip))) = h.join() {
            discovered_per_loc
                .entry(loc_ip)
                .or_default()
                .push((pub_ip, pub_port));
            if let Ok(mut guard) = cache_lock.lock() {
                guard.insert(loc_ip, (pub_ip, pub_port));
            }
        }
    }

    // Fallback to last known public IP for any local NIC that suffered transient 100% UDP loss
    if let Ok(guard) = cache_lock.lock() {
        for &loc_ip in &host_ips {
            if !discovered_per_loc.contains_key(&loc_ip) {
                if let Some(&(cached_ip, cached_port)) = guard.get(&loc_ip) {
                    logx::info(
                        "RTC",
                        &format!(
                            "Using cached UDP srflx {} -> {}:{} for TURN permission",
                            loc_ip, cached_ip, cached_port
                        ),
                    );
                    discovered_per_loc
                        .entry(loc_ip)
                        .or_default()
                        .push((cached_ip, cached_port));
                }
            }
        }
    }

    let mut seen_ips = HashSet::new();
    let mut extra_lines = Vec::new();
    let mut cand_seq = 0usize;
    for &loc_ip in &host_ips {
        if let Some(list) = discovered_per_loc.get(&loc_ip) {
            for &(pub_ip, pub_port) in list {
                if seen_ips.insert(pub_ip) && !offer_sdp.contains(&pub_ip.to_string()) {
                    logx::info(
                        "RTC",
                        &format!(
                            "Discovered UDP srflx {} -> {}:{} for TURN permission",
                            loc_ip, pub_ip, pub_port
                        ),
                    );
                    extra_lines.push(format!(
                        "a=candidate:{} 1 udp 1694498815 {} {} typ srflx raddr {} rport {}",
                        770000 + cand_seq,
                        pub_ip,
                        pub_port,
                        loc_ip,
                        pub_port
                    ));
                    cand_seq += 1;
                }
            }
        }
    }
    if extra_lines.is_empty() {
        return offer_sdp.to_string();
    }

    let mut out = Vec::new();
    let mut injected = false;
    for ln in offer_sdp.lines() {
        out.push(ln.trim_end_matches('\r').to_string());
        if !injected && ln.trim() == "a=mid:0" {
            out.extend(extra_lines.clone());
            injected = true;
        }
    }
    format!("{}\r\n", out.join("\r\n"))
}

pub async fn exchange_offer_custom_url(
    endpoint: &str,
    api_key: Option<&str>,
    prompt: &str,
    offer_sdp: &str,
    model: &str,
    reasoning: &str,
    proxy_override: Option<&str>,
) -> Result<SignalingAnswer, SignalingError> {
    let target_url = normalize_signaling_url(endpoint).map_err(SignalingError::Other)?;
    let enriched_sdp = tokio::task::spawn_blocking({
        let raw = offer_sdp.to_string();
        move || enrich_offer_with_udp_srflx(&raw)
    })
    .await
    .unwrap_or_else(|_| offer_sdp.to_string());
    let payload = build_bootstrap_payload(prompt, &enriched_sdp, model, reasoning);
    let routes = build_route_plan(proxy_override);

    let t0 = Instant::now();
    let mut last_err = String::new();

    for (idx, (label, px_url, conn_s, _tot_s, h1_only)) in routes.into_iter().enumerate() {
        // Allow up to 25s for remote aiortc + Cloudflare Realtime TURN candidate gathering
        let client = match build_http_client(px_url.as_deref(), conn_s.max(6.0), 25, h1_only) {
            Ok(c) => c,
            Err(e) => {
                last_err = e;
                continue;
            }
        };

        let mut req = client
            .post(&target_url)
            .header("Content-Type", "application/json")
            .header(
                "User-Agent",
                "Skydive/1.0 (Windows 10.0.26100) SkydiveEvents/1",
            )
            .json(&payload);

        if let Some(k) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.header("Authorization", format!("Bearer {}", k));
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
                        .or_else(|| parsed.get("sdp"))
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
                        .or_else(|| parsed.get("session_id"))
                        .and_then(|i| i.as_str())
                        .map(|s| s.to_string());
                    let elapsed_ms = t0.elapsed().as_millis();
                    logx::info(
                        "HTTP",
                        &format!(
                            "POST {} -> HTTP {} ({}, route={}, {} ms)",
                            target_url,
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
                    &format!(
                        "Custom signaling attempt {} ({}) HTTP {}: {}",
                        idx + 1,
                        label,
                        code,
                        detail
                    ),
                );
                if code == 401 {
                    return Err(SignalingError::AuthExpired(format!(
                        "Unauthorized (HTTP 401): {}",
                        detail
                    )));
                }
                if matches!(code, 400 | 403 | 404 | 422) {
                    return Err(SignalingError::Other(format!("HTTP {}: {}", code, detail)));
                }
                last_err = format!("HTTP {}: {}", code, detail);
            }
            Err(e) => {
                let chain = format_error_chain(&e);
                logx::warn(
                    "HTTP",
                    &format!(
                        "Custom signaling attempt {} ({}) failed: {}",
                        idx + 1,
                        label,
                        chain
                    ),
                );
                last_err = format!("Network error ({}): {}", label, chain);
            }
        }
        tokio::time::sleep(Duration::from_millis(250 * (idx as u64 + 1))).await;
    }

    Err(SignalingError::Other(last_err))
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

// Authenticated self-hosted relay-only RTC. Existing legacy and official functions remain unchanged.
// One trust/route/pool per local attempt; GET can retry, the first SDP POST is never replayed.
use std::sync::atomic::{AtomicBool, Ordering};

fn rust_native_url(endpoint:&str)->Result<reqwest::Url,SignalingError>{
    let raw=normalize_signaling_url(endpoint).map_err(SignalingError::Other)?;
    let u=reqwest::Url::parse(&raw).map_err(|_|SignalingError::Other("Invalid native URL".into()))?;
    let loopback=u.host_str().is_some_and(|h|h=="localhost"||h=="127.0.0.1"||h=="[::1]");
    if (u.scheme()!="https"&&!(u.scheme()=="http"&&loopback))||!u.username().is_empty()||u.password().is_some()||u.query().is_some()||u.fragment().is_some(){return Err(SignalingError::Other("Native RTC requires authenticated HTTPS".into()))}Ok(u)
}
fn rust_native_client(proxy:Option<&str>)->Result<reqwest::Client,SignalingError>{
    // Preserve certificate validation, original explicit proxy/direct IPv4 and no redirects.
    // The default reqwest policy retries some protocol NACKs. Do not delegate SDP replay.
    let mut b=reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(25));
    if let Some(p)=proxy.filter(|p|!p.eq_ignore_ascii_case("direct")&&!p.eq_ignore_ascii_case("none")){
        let p=if p.contains("://"){p.to_owned()}else{format!("http://{p}")};b=b.proxy(reqwest::Proxy::all(p).map_err(|_|SignalingError::Other("Invalid native proxy".into()))?);
    }else{b=b.no_proxy().local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));}
    b.build().map_err(|_|SignalingError::Other("Native TLS client failed".into()))
}
// Deliberately use only reqwest's typed public categories; never display URL, token,
// request/response body, low-level chain, prompt, SDP, proxy address or credential.
fn native_error_kind(e:&reqwest::Error)->&'static str {
    if e.is_builder() {"request_builder"}
    else if e.is_connect() && e.is_timeout() {"connect_timeout"}
    else if e.is_connect() {"connect_failure"}
    else if e.is_timeout() {"io_or_response_timeout"}
    else if e.is_redirect() {"redirect"}
    else if e.is_body() {"body_transport"}
    else if e.is_decode() {"decode"}
    else if e.is_request() {"request_transport"}
    else {"transport_unknown"}
}
fn native_http(stage:&str,code:u16)->SignalingError {
    let s=format!("Native {stage} HTTP {code}");
    if matches!(code,401|403){SignalingError::AuthExpired(s)}else{SignalingError::Other(s)}
}
fn native_stage(stage:&str,attempt:usize,started:Instant,status:Option<u16>,kind:&str){
    logx::info("HTTP",&format!("Native RTC stage={stage} attempt={attempt} elapsed_ms={} status={} outcome={kind}",
        started.elapsed().as_millis(),status.map_or_else(||"none".into(),|v|v.to_string())));
}
async fn native_cancelled(stop:&AtomicBool){
    while !stop.load(Ordering::Acquire){tokio::time::sleep(Duration::from_millis(50)).await;}
}
fn native_retryable_get_http(code:u16)->bool {matches!(code,408|429|500|502|503|504|520|521|522|523|524)}
// A gateway-generated HTTP error can follow an admitted offer whose response was lost.
// This is only eligibility to ask the authenticated admission ledger, NEVER direct retry.
fn native_retirement_eligible_gateway(code:u16)->bool{matches!(code,502|503|504|520|522|524)}
fn native_admission_id_sha256(id:&str)->String{
    ring::digest::digest(&ring::digest::SHA256,id.as_bytes()).as_ref().iter().map(|b|format!("{b:02x}")).collect()
}
fn native_retry_get_error(kind:&str)->bool {matches!(kind,"connect_timeout"|"connect_failure"|"io_or_response_timeout"|"body_transport"|"response_stream_decode"|"request_transport"|"transport_unknown")}
async fn rust_bounded_bytes(mut r:reqwest::Response,limit:usize)->Result<Vec<u8>,&'static str>{
    let mut b=Vec::new();
    while let Some(x)=r.chunk().await.map_err(|e|if e.is_decode(){"response_stream_decode"}else{native_error_kind(&e)})?{
        if x.len()>limit.saturating_sub(b.len()){return Err("response_too_large")}
        b.extend_from_slice(&x);
    }
    Ok(b)
}
async fn rust_bounded_response(r:reqwest::Response,limit:usize)->Result<Value,&'static str>{
    serde_json::from_slice(&rust_bounded_bytes(r,limit).await?).map_err(|_|"response_invalid_json")
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeRetireProof{schema:String,request_id:String,status:String,retry_safe:bool}

const ADMISSION_CAP:&str="opendive_signaling_admission_v1";
pub struct NativeSignaling {
    url:reqwest::Url,
    key:String,
    client:reqwest::Client,
    post_attempted:bool,
    admission:AtomicBool,
    unknown_post:Option<String>,
    abort_attempted:bool,
    retired_proven:bool,
    fresh_used:bool,
    generation:u8,
}
impl NativeSignaling{
    pub fn new(endpoint:&str,key:Option<&str>,proxy:Option<&str>)->Result<Self,SignalingError>{
        let key=key.map(str::trim).filter(|k|!k.is_empty()).ok_or_else(||SignalingError::AuthExpired("Native RTC requires the server API key".into()))?;
        Ok(Self{url:rust_native_url(endpoint)?,key:key.to_owned(),client:rust_native_client(proxy)?,post_attempted:false,admission:AtomicBool::new(false),unknown_post:None,abort_attempted:false,retired_proven:false,fresh_used:false,generation:0})
    }
    pub async fn fetch_turn_leases(&self,stop:&AtomicBool)->Result<Vec<crate::net::rtc::TurnLease>,SignalingError>{
        self.fetch_turn_leases_with(stop,[Duration::ZERO,Duration::from_secs(2),Duration::from_secs(5)],Duration::from_secs(12)).await
    }
    // The private helper is the same production control path; tests shorten only explicit deadlines.
    async fn fetch_turn_leases_with(&self,stop:&AtomicBool,delays:[Duration;3],timeout:Duration)->Result<Vec<crate::net::rtc::TurnLease>,SignalingError>{
        self.admission.store(false,Ordering::Release);
        let mut url=self.url.clone();url.set_path("/v1/rtc/ice_servers");
        let start=Instant::now();let mut last=SignalingError::Other("Native TURN lease unavailable".into());
        let budget=timeout.saturating_mul(3).saturating_add(delays[1]).saturating_add(delays[2]);
        let mut retry_after=Duration::ZERO;
        for (index,delay) in delays.into_iter().enumerate(){
            let attempt=index+1;
            if stop.load(Ordering::Acquire){return Err(SignalingError::Other("Native TURN lease cancelled before POST".into()))}
            let delay=delay.max(retry_after);retry_after=Duration::ZERO;
            let remaining=budget.saturating_sub(start.elapsed());
            if remaining<=delay{return Err(last)}
            tokio::select!{biased; _=native_cancelled(stop)=>return Err(SignalingError::Other("Native TURN lease cancelled before POST".into())),_=tokio::time::sleep(delay)=>{}}
            let timeout=timeout.min(budget.saturating_sub(start.elapsed()));
            if timeout.is_zero(){return Err(last)}
            let t=Instant::now();
            let response=tokio::select!{biased; _=native_cancelled(stop)=>return Err(SignalingError::Other("Native TURN lease cancelled before POST".into())),r=self.client.get(url.clone()).bearer_auth(&self.key).timeout(timeout).send()=>r};
            let r=match response{
                Ok(v)=>v,Err(e)=>{
                    let k=native_error_kind(&e);native_stage("lease_headers",attempt,t,None,k);
                    last=SignalingError::Other(format!("Native TURN lease {k} (attempt {attempt})"));
                    if !native_retry_get_error(k){return Err(last)}
                    continue
                }
            };
            let code=r.status().as_u16();
            native_stage("lease_headers",attempt,t,Some(code),"http_response");
            if matches!(code,401|403){return Err(native_http("TURN lease",code))}
            if matches!(code,404|405){if self.generation!=0{return Err(native_http("fresh TURN lease",code))}return Ok(Vec::new())}
            if !r.status().is_success(){
                last=native_http("TURN lease",code);
                if !native_retryable_get_http(code){return Err(last)}
                // Never retry faster than a server's explicit delta-seconds. If unparseable date
                // or out of the remaining budget, fail without another request.
                if let Some(h)=r.headers().get(reqwest::header::RETRY_AFTER){
                    let Some(secs)=h.to_str().ok().and_then(|s|s.parse::<u64>().ok())else{return Err(last)};
                    retry_after=Duration::from_secs(secs);
                }
                continue
            }
            let v=match tokio::select!{biased; _=native_cancelled(stop)=>return Err(SignalingError::Other("Native TURN lease cancelled before POST".into())),v=rust_bounded_response(r,32768)=>v}{
                Ok(v)=>v,Err(k)=>{
                    native_stage("lease_body",attempt,t,Some(code),k);
                    last=SignalingError::Other(format!("Native TURN lease {k} (attempt {attempt})"));
                    if native_retry_get_error(k){continue}return Err(last)
                }
            };
            native_stage("lease_body",attempt,t,Some(code),"parsed");
            if v["schema"]!="opendive_rtc_ephemeral_lease_v1"||v["remaining_s"].as_f64().unwrap_or(0.0)<45.0{return Err(SignalingError::Other("Native RTC lease unavailable".into()))}
            let cap=v["signaling_admission"].as_str()==Some(ADMISSION_CAP);
            if self.generation!=0&&!cap{return Err(SignalingError::Other("Native fresh lease admission capability missing".into()))}
            let mut udp=None;let mut tcp=None;
            let rows=v["ice_servers"].as_array().ok_or_else(||SignalingError::Other("Native ICE lease shape".into()))?;
            for row in rows.iter().take(8){
                let(Some(user),Some(cred),Some(urls))=(row["username"].as_str(),row["credential"].as_str(),row["urls"].as_array())else{continue};
                if user.is_empty()||cred.is_empty()||user.len()>512||cred.len()>512{continue}
                for u in urls.iter().take(16).filter_map(|x|x.as_str()){
                    for p in ["3478","80","443"]{
                        if (u==format!("turn:turn.cloudflare.com:{p}")||u==format!("turn:turn.cloudflare.com:{p}?transport=udp"))&&udp.is_none(){udp=Some(crate::net::rtc::TurnLease{url:u.to_owned(),username:user.to_owned(),credential:cred.to_owned()});}
                        if u==format!("turn:turn.cloudflare.com:{p}?transport=tcp")&&tcp.is_none(){tcp=Some(crate::net::rtc::TurnLease{url:u.to_owned(),username:user.to_owned(),credential:cred.to_owned()});}
                    }
                }
            }
            let leases:Vec<_>=[udp,tcp].into_iter().flatten().collect();if leases.is_empty(){return Err(SignalingError::Other("No valid official TURN relay lease".into()))}self.admission.store(cap,Ordering::Release);return Ok(leases)
        }Err(last)
    }
    // Only a real service capability on the current authorized route allows exact old-ID retirement.
    // The second local attempt is never eligible for recovery.
    pub fn can_retire_unknown(&self)->bool{
        self.generation==0&&self.admission.load(Ordering::Acquire)&&self.unknown_post.is_some()&&self.post_attempted&&!self.abort_attempted&&!self.fresh_used
    }
    pub async fn retire_unknown_offer(&mut self,stop:&AtomicBool)->Result<(),SignalingError>{
        self.retire_unknown_with_timeout(stop,Duration::from_secs(30)).await
    }
    async fn retire_unknown_with_timeout(&mut self,stop:&AtomicBool,timeout:Duration)->Result<(),SignalingError>{
        if !self.can_retire_unknown()||stop.load(Ordering::Acquire){return Err(SignalingError::Other("Native admission retirement unavailable".into()))}
        self.abort_attempted=true;
        let id=self.unknown_post.as_deref().ok_or_else(||SignalingError::Other("Native admission ID missing".into()))?;
        let mut url=self.url.clone();url.set_path("/v1/rtc/abort_offer");
        let started=Instant::now();
        logx::info("HTTP",&format!("Native RTC stage=admission_retire_dispatch request_id_sha256={}",native_admission_id_sha256(id)));
        let req=self.client.post(url).bearer_auth(&self.key).json(&json!({"request_id":id})).timeout(timeout).build().map_err(|_|SignalingError::Other("Native admission retirement request invalid".into()))?;
        let res=tokio::select!{biased;_=native_cancelled(stop)=>return Err(SignalingError::Other("Native admission retirement cancelled".into())),r=self.client.execute(req)=>r};
        let r=match res{Ok(r)=>r,Err(e)=>{let k=native_error_kind(&e);native_stage("admission_retire_headers",1,started,None,k);return Err(SignalingError::Other(format!("Native admission retirement unknown: {k}")))}};
        let code=r.status().as_u16();native_stage("admission_retire_headers",1,started,Some(code),"http_response");
        if code!=200{return Err(native_http("admission retirement",code))}
        let bytes=tokio::select!{biased;_=native_cancelled(stop)=>return Err(SignalingError::Other("Native admission retirement cancelled".into())),v=rust_bounded_bytes(r,1024)=>v}.map_err(|k|SignalingError::Other(format!("Native admission retirement unknown: {k}")))?;
        let proof=serde_json::from_slice::<NativeRetireProof>(&bytes).is_ok_and(|v|
            v.schema==ADMISSION_CAP&&v.request_id==id&&v.status=="retired_no_session"&&v.retry_safe);
        native_stage("admission_retire_body",1,started,Some(code),if proof{"retired_no_session"}else{"not_retry_safe"});
        if !proof{return Err(SignalingError::Other("Native admission no exact retired-no-session proof".into()))}
        self.retired_proven=true;Ok(())
    }
    // The caller must independently prove local RTC close+worker join. No method can un-set
    // post_attempted or reuse the old ID. Clone only the already authenticated route and pool.
    pub fn fresh_after_retirement(&mut self,local_close_proven:bool)->Result<Self,SignalingError>{
        if !local_close_proven||self.generation!=0||!self.retired_proven||self.fresh_used||!self.abort_attempted||!self.post_attempted||self.unknown_post.is_none(){return Err(SignalingError::Other("Native fresh attempt not authorized".into()))}
        self.fresh_used=true;
        Ok(Self{url:self.url.clone(),key:self.key.clone(),client:self.client.clone(),post_attempted:false,admission:AtomicBool::new(false),unknown_post:None,abort_attempted:false,retired_proven:false,fresh_used:false,generation:1})
    }
    pub async fn exchange_offer_once(&mut self,prompt:&str,offer:&str,model:&str,reasoning:&str,stop:&AtomicBool)->Result<SignalingAnswer,SignalingError>{
        self.exchange_offer_with_timeout(prompt,offer,model,reasoning,stop,Duration::from_secs(25)).await
    }
    async fn exchange_offer_with_timeout(&mut self,prompt:&str,offer:&str,model:&str,reasoning:&str,stop:&AtomicBool,timeout:Duration)->Result<SignalingAnswer,SignalingError>{
        if self.post_attempted{return Err(SignalingError::Other("Native SDP POST already attempted; no duplicate POST".into()))}
        if self.generation!=0&&!self.admission.load(Ordering::Acquire){return Err(SignalingError::Other("Native fresh attempt requires newly authorized lease".into()))}
        if stop.load(Ordering::Acquire){return Err(SignalingError::Other("Native signaling cancelled before POST".into()))}
        if offer.len()>65536||offer.lines().filter(|l|l.starts_with("a=candidate:")).any(|l|l.split_whitespace().nth(7)!=Some("relay"))||!offer.contains("a=end-of-candidates"){return Err(SignalingError::Other("Native offer not relay-complete".into()))}
        let request_id=uuid::Uuid::new_v4().simple().to_string();
        let mut payload=build_bootstrap_payload(prompt,offer,model,reasoning);
        if self.admission.load(Ordering::Acquire){
            payload["signaling_admission"]=json!({"schema":ADMISSION_CAP,"request_id":request_id});
        }
        let req=self.client.post(self.url.clone()).bearer_auth(&self.key).header("Idempotency-Key",&request_id).json(&payload).timeout(timeout).build().map_err(|e|SignalingError::Other(format!("Native signaling POST not dispatched: {}",native_error_kind(&e))))?;
        if stop.load(Ordering::Acquire){return Err(SignalingError::Other("Native signaling cancelled before POST".into()))}
        self.post_attempted=true;
        self.unknown_post=Some(request_id.clone());
        let t=Instant::now();
        logx::info("HTTP",&format!("Native RTC stage=sdp_dispatch attempt={} request_id_sha256={}",self.generation+1,native_admission_id_sha256(&request_id)));
        let result=tokio::select!{biased; _=native_cancelled(stop)=>{native_stage("sdp_headers",usize::from(self.generation)+1,t,None,"cancelled_unknown");return Err(SignalingError::Other("Native signaling cancelled after POST dispatch; no duplicate POST".into()))},r=self.client.execute(req)=>r};
        let r=match result{
            Ok(r)=>r,
            Err(e)=>{let k=native_error_kind(&e);native_stage("sdp_headers",usize::from(self.generation)+1,t,None,k);return Err(SignalingError::Other(format!("Native signaling POST unknown: {k}; no duplicate POST")))}
        };
        let code=r.status().as_u16();native_stage("sdp_headers",usize::from(self.generation)+1,t,Some(code),"http_response");
        if !r.status().is_success(){
            if !(self.generation==0&&self.admission.load(Ordering::Acquire)&&native_retirement_eligible_gateway(code)){self.unknown_post=None;}
            return Err(native_http("signaling",code))
        }
        let v=match tokio::select!{biased; _=native_cancelled(stop)=>{native_stage("sdp_body",usize::from(self.generation)+1,t,Some(code),"cancelled_unknown");return Err(SignalingError::Other("Native signaling cancelled after POST response; no duplicate POST".into()))},v=rust_bounded_response(r,131072)=>v}{
            Ok(v)=>v,Err(k)=>{
                native_stage("sdp_body",usize::from(self.generation)+1,t,Some(code),k);
                // Authoritative malformed/oversized JSON is not considered a transient stream loss.
                if matches!(k,"response_invalid_json"|"response_too_large"){self.unknown_post=None;}
                return Err(SignalingError::Other(format!("Native signaling answer unknown: {k}; no duplicate POST")))
            }
        };
        let Some(sdp)=v["transport"]["sdp"].as_str().filter(|x|x.len()<=65536).map(str::to_owned)else{self.unknown_post=None;return Err(SignalingError::Other("Native answer SDP missing; no duplicate POST".into()))};
        let session_id=v["session"]["id"].as_str().or_else(||v["session_id"].as_str()).map(str::to_owned);
        native_stage("sdp_body",usize::from(self.generation)+1,t,Some(code),"parsed");
        self.unknown_post=None;
        Ok(SignalingAnswer{sdp,session_id})
    }
}

#[cfg(test)]
mod native_signaling_loopback {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc,Mutex};
    use tokio::io::{AsyncReadExt,AsyncWriteExt};
    use tokio::net::{TcpListener,TcpStream};
    const KEY:&str="synthetic-local-only-no-real-credential";
    const OFFER:&str="v=0\r\na=candidate:1 1 udp 1 192.0.2.1 9999 typ relay\r\na=end-of-candidates\r\n";
    const LEASE:&str=r#"{"schema":"opendive_rtc_ephemeral_lease_v1","remaining_s":120,"ice_servers":[{"urls":["turn:turn.cloudflare.com:3478"],"username":"fixture-only-user","credential":"fixture-only-fake"}]}"#;
    const LEASE_ADMISSION:&str=r#"{"schema":"opendive_rtc_ephemeral_lease_v1","remaining_s":120,"ice_servers":[{"urls":["turn:turn.cloudflare.com:3478"],"username":"fixture-only-user","credential":"fixture-only-fake"}],"signaling_admission":"opendive_signaling_admission_v1"}"#;
    const ANSWER:&str=r#"{"transport":{"sdp":"local-test-answer-only"},"session":{"id":"fixture-session"}}"#;
    enum Reply{Http(u16,&'static str,Option<u64>),Drop,Truncated,Delayed,Retire(u8)}
    #[derive(Clone,Debug)]
    struct Seen{conn:usize,get:bool,post:bool,abort:bool,header_ok:bool,id_ok:bool,id:Option<String>,marker_ok:bool,abort_exact:bool}
    #[derive(Default)]
    struct State{accepted:usize,requests:Vec<Seen>,replies:VecDeque<Reply>}
    struct Fixture{ep:String,state:Arc<Mutex<State>>,task:tokio::task::JoinHandle<()>}
    impl Drop for Fixture{fn drop(&mut self){self.task.abort()}}
    async fn read_request(s:&mut TcpStream)->Option<(String,Vec<u8>)>{
        let mut header=Vec::new();let mut byte=[0u8;1];
        while !header.ends_with(b"\r\n\r\n"){
            if s.read_exact(&mut byte).await.is_err(){return None}
            header.extend_from_slice(&byte);
            if header.len()>32768{return None}
        }
        let h=String::from_utf8(header).ok()?;
        let size=h.lines().find_map(|l|{let(k,v)=l.split_once(':')?;if k.eq_ignore_ascii_case("content-length"){v.trim().parse::<usize>().ok()}else{None}}).unwrap_or(0);
        if size>131072{return None}
        let mut body=vec![0;size];s.read_exact(&mut body).await.ok()?;
        Some((h,body))
    }
    async fn handle(mut s:TcpStream,conn:usize,state:Arc<Mutex<State>>){
        loop{
            let Some((header,body))=read_request(&mut s).await else{return};
            let get=header.starts_with("GET /v1/rtc/ice_servers HTTP/1.1");
            let post=header.starts_with("POST /realtime/sd HTTP/1.1");
            let header_ok=header.lines().any(|l|l.split_once(':').is_some_and(|(k,v)|k.eq_ignore_ascii_case("authorization")&&v.trim()==format!("Bearer {KEY}")));
            let abort=header.starts_with("POST /v1/rtc/abort_offer HTTP/1.1");
            let id=header.lines().find_map(|l|{let(k,v)=l.split_once(':')?;k.eq_ignore_ascii_case("idempotency-key").then(||v.trim().to_owned())});
            let parsed=serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
            let id_ok=post&&!body.is_empty()&&id.as_ref().is_some_and(|v|v.len()==32&&v.bytes().all(|b|b.is_ascii_hexdigit()&&!b.is_ascii_uppercase()));
            let marker_ok=id_ok&&parsed["signaling_admission"].as_object().is_some_and(|o|o.len()==2)
               &&parsed["signaling_admission"]["schema"].as_str()==Some(ADMISSION_CAP)&&parsed["signaling_admission"]["request_id"].as_str()==id.as_deref();
            let old=if abort{parsed["request_id"].as_str().map(str::to_owned)}else{None};
            let (reply,abort_exact)={let mut a=state.lock().unwrap();
                let abort_exact=abort&&parsed.as_object().is_some_and(|o|o.len()==1)&&old.is_some()&&id.is_none()&&a.requests.iter().rev().find(|x|x.post).is_some_and(|x|x.id==old);
                a.requests.push(Seen{conn,get,post,abort,header_ok,id_ok,id:if abort{old.clone()}else{id},marker_ok,abort_exact});(a.replies.pop_front().unwrap_or(Reply::Http(500,"",None)),abort_exact)};
            match reply{
                Reply::Retire(mode)=>{
                    assert!(abort_exact);
                    let id=old.unwrap();
                    let valid=json!({"schema":ADMISSION_CAP,"request_id":id,"status":"retired_no_session","retry_safe":true});
                    let mut v=valid.clone();
                    let out_body=match mode{
                        0=>v.to_string(),
                        1=>{v["status"]=json!("not_retry_safe");v["retry_safe"]=json!(false);v.to_string()},
                        2=>{v["request_id"]=json!("00000000000000000000000000000000");v.to_string()},
                        3=>{v["extra"]=json!(true);v.to_string()},
                        4=>format!("{{\"retry_safe\":false,{}",valid.to_string().trim_start_matches('{')),
                        _=>panic!("unexpected mode")
                    };
                    let out=format!("HTTP/1.1 200 Synthetic\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{out_body}",out_body.len());
                    if s.write_all(out.as_bytes()).await.is_err(){return}
                }
                Reply::Drop=>return,
                Reply::Delayed=>{tokio::time::sleep(Duration::from_millis(500)).await;return},
                Reply::Truncated=>{let _=s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 45\r\nConnection: close\r\n\r\n{\"a\":").await;return},
                Reply::Http(code,body,after)=>{
                    let extra=after.map_or(String::new(),|n|format!("Retry-After: {n}\r\n"));
                    let out=format!("HTTP/1.1 {code} Synthetic\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: keep-alive\r\n\r\n{body}",body.len());
                    if s.write_all(out.as_bytes()).await.is_err(){return}
                }
            }
        }
    }
    impl Fixture{
        async fn start(replies:Vec<Reply>)->Self{
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ep=format!("http://{}",listener.local_addr().unwrap());
            let state=Arc::new(Mutex::new(State{replies:replies.into(),..State::default()}));
            let other=state.clone();
            let task=tokio::spawn(async move{
                let mut workers=tokio::task::JoinSet::new();
                loop{
                    tokio::select!{
                        r=listener.accept()=>{let Ok((s,addr))=r else{break};assert!(addr.ip().is_loopback());let conn={let mut a=other.lock().unwrap();a.accepted+=1;a.accepted};workers.spawn(handle(s,conn,other.clone()));}
                        _=workers.join_next(),if !workers.is_empty()=>{}
                    }
                }
            });
            Self{ep,state,task}
        }
        fn attempt(&self)->NativeSignaling{NativeSignaling::new(&self.ep,Some(KEY),Some("direct")).unwrap()}
        fn seen(&self)->Vec<Seen>{self.state.lock().unwrap().requests.clone()}
        fn trace(&self,g:usize,p:usize)->Vec<Seen>{
            let seen=self.seen();
            assert_eq!(seen.iter().filter(|s|s.get).count(),g);
            assert_eq!(seen.iter().filter(|s|s.post).count(),p);
            assert_eq!(seen.len(),g+p);
            assert!(seen.iter().all(|s|s.header_ok&&(!s.post||s.id_ok)&&!s.abort&&!s.marker_ok));
            seen
        }
    }
    async fn get(s:&NativeSignaling,stop:&AtomicBool)->Result<Vec<crate::net::rtc::TurnLease>,SignalingError>{
        s.fetch_turn_leases_with(stop,[Duration::ZERO,Duration::from_millis(5),Duration::from_millis(8)],Duration::from_secs(1)).await
    }
    async fn post(s:&mut NativeSignaling,stop:&AtomicBool,ms:u64)->Result<SignalingAnswer,SignalingError>{
        s.exchange_offer_with_timeout("synthetic public task",OFFER,"sd-fast","low",stop,Duration::from_millis(ms)).await
    }
    fn err<T>(v:Result<T,SignalingError>)->String{match v{Ok(_)=>panic!("unexpected success"),Err(e)=>e.message().to_owned()}}
    #[tokio::test]
    async fn same_pool_get_retry_then_one_post(){
        let f=Fixture::start(vec![Reply::Http(503,"",None),Reply::Http(200,LEASE,None),Reply::Http(201,ANSWER,None)]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);
        assert_eq!(get(&s,&stop).await.unwrap().len(),1);
        let v=post(&mut s,&stop,1000).await.unwrap();assert_eq!(v.session_id.as_deref(),Some("fixture-session"));
        assert!(err(post(&mut s,&stop,1000).await).contains("already attempted"));
        let seen=f.trace(2,1);assert_eq!(seen[1].conn,seen[2].conn);
    }
    #[tokio::test]
    async fn dropped_get_retry_and_fully_received_post_lost_reply_no_replay(){
        let f=Fixture::start(vec![Reply::Drop,Reply::Http(200,LEASE,None),Reply::Drop]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);
        assert_eq!(get(&s,&stop).await.unwrap().len(),1);
        assert!(err(post(&mut s,&stop,1000).await).contains("POST unknown"));
        assert!(err(post(&mut s,&stop,1000).await).contains("already attempted"));
        f.trace(2,1);
    }
    #[tokio::test]
    async fn post_header_timeout_and_cancel_are_not_replayed(){
        let f=Fixture::start(vec![Reply::Http(200,LEASE,None),Reply::Delayed]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);
        get(&s,&stop).await.unwrap();
        let e=err(post(&mut s,&stop,100).await);assert!(e.contains("io_or_response_timeout")&&e.contains("no duplicate POST"));
        assert!(err(post(&mut s,&stop,1000).await).contains("already attempted"));f.trace(1,1);
    }
    #[tokio::test]
    async fn incomplete_get_body_can_retry_but_post_body_cannot(){
        let f=Fixture::start(vec![Reply::Truncated,Reply::Http(200,LEASE,None),Reply::Truncated]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);
        get(&s,&stop).await.unwrap();
        assert!(err(post(&mut s,&stop,1000).await).contains("answer unknown"));
        assert!(err(post(&mut s,&stop,1000).await).contains("already attempted"));f.trace(2,1);
    }
    #[tokio::test]
    async fn auth_permanent_http_redirect_and_rate_limit_no_get_retry(){
        for (code,after) in [(401,None),(403,None),(400,None),(302,None),(429,Some(60))]{
            let f=Fixture::start(vec![Reply::Http(code,"",after)]).await;
            let s=f.attempt();let stop=AtomicBool::new(false);let e=err(get(&s,&stop).await);
            assert!(e.contains(&format!("HTTP {code}")));f.trace(1,0);
        }
    }
    #[tokio::test]
    async fn malformed_json_is_not_a_transport_retry(){
        let f=Fixture::start(vec![Reply::Http(200,"{",None)]).await;
        let s=f.attempt();let stop=AtomicBool::new(false);assert!(err(get(&s,&stop).await).contains("response_invalid_json"));f.trace(1,0);
    }
    #[tokio::test]
    async fn repeated_get_transient_is_bounded_three(){
        let f=Fixture::start(vec![Reply::Http(503,"",None),Reply::Http(503,"",None),Reply::Http(503,"",None)]).await;
        let s=f.attempt();let stop=AtomicBool::new(false);assert!(err(get(&s,&stop).await).contains("HTTP 503"));f.trace(3,0);
    }
    #[tokio::test]
    async fn explicit_post_http_error_never_replayed(){
        for code in [401,403,429,503,302]{
            let f=Fixture::start(vec![Reply::Http(200,LEASE,None),Reply::Http(code,"",None)]).await;
            let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();
            assert!(err(post(&mut s,&stop,1000).await).contains(&format!("HTTP {code}")));
            assert!(err(post(&mut s,&stop,1000).await).contains("already attempted"));f.trace(1,1);
        }
    }
    #[tokio::test]
    async fn before_dispatch_cancellation_and_nonrelay_offer_fails_without_post(){
        let f=Fixture::start(vec![]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(true);
        assert!(err(get(&s,&stop).await).contains("cancelled before POST"));
        assert!(err(post(&mut s,&stop,1000).await).contains("cancelled before POST"));
        stop.store(false,Ordering::Release);
        assert!(err(s.exchange_offer_with_timeout("public","v=0\r\na=candidate:1 1 udp 1 192.0.2.1 9999 typ host\r\na=end-of-candidates\r\n","sd-fast","low",&stop,Duration::from_secs(1)).await).contains("not relay-complete"));
        f.trace(0,0);assert!(!s.post_attempted);
    }
    #[tokio::test]
    async fn after_received_post_cancel_inflight_and_block_duplicate(){
        let f=Fixture::start(vec![Reply::Http(200,LEASE,None),Reply::Delayed]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();
        let trigger=async{
            tokio::time::timeout(Duration::from_secs(1),async{while !f.seen().iter().any(|s|s.post){tokio::time::sleep(Duration::from_millis(2)).await;}}).await.unwrap();
            stop.store(true,Ordering::Release);
        };
        let (r,())=tokio::join!(post(&mut s,&stop,1000),trigger);
        assert!(err(r).contains("cancelled after POST dispatch"));stop.store(false,Ordering::Release);
        assert!(err(post(&mut s,&stop,1000).await).contains("already attempted"));f.trace(1,1);
    }
    #[tokio::test]
    async fn legacy_no_capability_never_sends_abort_or_fresh_offer(){
        let f=Fixture::start(vec![Reply::Http(200,LEASE,None),Reply::Drop]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();
        assert!(err(post(&mut s,&stop,1000).await).contains("POST unknown"));
        assert!(!s.can_retire_unknown());
        assert!(s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.is_err());
        assert!(s.fresh_after_retirement(true).is_err());f.trace(1,1);
    }
    #[tokio::test]
    async fn exact_same_id_retirement_one_new_lease_new_post_no_third(){
        let f=Fixture::start(vec![Reply::Http(200,LEASE_ADMISSION,None),Reply::Drop,Reply::Retire(0),Reply::Http(200,LEASE_ADMISSION,None),Reply::Http(201,ANSWER,None)]).await;
        let mut old=f.attempt();let stop=AtomicBool::new(false);get(&old,&stop).await.unwrap();
        assert!(err(post(&mut old,&stop,1000).await).contains("POST unknown"));
        assert!(old.can_retire_unknown());assert!(old.fresh_after_retirement(true).is_err());
        old.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.unwrap();
        assert!(old.fresh_after_retirement(false).is_err());
        let mut fresh=old.fresh_after_retirement(true).unwrap();assert!(old.fresh_after_retirement(true).is_err());
        assert!(err(post(&mut fresh,&stop,1000).await).contains("newly authorized lease"));
        get(&fresh,&stop).await.unwrap();
        let new_offer=OFFER.replace("9999","9998");
        let ans=fresh.exchange_offer_with_timeout("synthetic public task",&new_offer,"sd-fast","low",&stop,Duration::from_secs(1)).await.unwrap();
        assert_eq!(ans.session_id.as_deref(),Some("fixture-session"));
        assert!(err(post(&mut old,&stop,1000).await).contains("already attempted"));
        assert!(err(post(&mut fresh,&stop,1000).await).contains("already attempted"));
        assert!(!fresh.can_retire_unknown());assert!(fresh.fresh_after_retirement(true).is_err());
        let seen=f.seen();assert_eq!(seen.len(),5);
        assert!(seen.iter().all(|s|s.header_ok));
        assert!(seen[0].get&&seen[1].post&&seen[1].marker_ok&&seen[2].abort&&seen[2].abort_exact&&seen[3].get&&seen[4].post&&seen[4].marker_ok);
        assert_eq!(seen[1].id,seen[2].id);assert_ne!(seen[1].id,seen[4].id);
    }
    #[tokio::test]
    async fn malformed_or_unsafe_or_missing_retirement_proof_never_fresh(){
        for reply in [Reply::Retire(1),Reply::Retire(2),Reply::Retire(3),Reply::Retire(4),Reply::Http(401,"",None),Reply::Http(503,"",None),Reply::Drop,Reply::Truncated]{
            let f=Fixture::start(vec![Reply::Http(200,LEASE_ADMISSION,None),Reply::Drop,reply]).await;
            let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();
            assert!(post(&mut s,&stop,1000).await.is_err());
            assert!(s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.is_err());
            assert!(s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.is_err());
            assert!(s.fresh_after_retirement(true).is_err());
            let seen=f.seen();assert_eq!(seen.len(),3);assert!(seen[1].marker_ok&&seen[2].abort_exact);
        }
    }
    #[tokio::test]
    async fn explicit_http_refusal_with_capability_is_not_unknown(){
        for code in [401,403,429,400,302,500,521,525,526]{
            let f=Fixture::start(vec![Reply::Http(200,LEASE_ADMISSION,None),Reply::Http(code,"",None)]).await;
            let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();
            assert!(err(post(&mut s,&stop,1000).await).contains(&format!("HTTP {code}")));assert!(!s.can_retire_unknown());
            assert!(s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.is_err());
            let seen=f.seen();assert_eq!(seen.len(),2);assert!(seen[1].marker_ok);
        }
    }
    #[tokio::test]
    async fn eligible_gateway_must_retire_exact_old_admission_before_any_new_offer(){
        for code in [502,503,504,520,522,524]{
            let f=Fixture::start(vec![Reply::Http(200,LEASE_ADMISSION,None),Reply::Http(code,"",None),Reply::Retire(0)]).await;
            let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();
            assert!(err(post(&mut s,&stop,1000).await).contains(&format!("HTTP {code}")));
            assert!(s.can_retire_unknown());assert!(s.fresh_after_retirement(true).is_err());
            assert!(err(post(&mut s,&stop,1000).await).contains("already attempted"));
            s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.unwrap();
            assert!(s.fresh_after_retirement(false).is_err());assert!(s.fresh_after_retirement(true).is_ok());
            let seen=f.seen();assert_eq!(seen.len(),3);assert!(seen[1].marker_ok&&seen[2].abort_exact);
        }
    }
    #[tokio::test]
    async fn authoritative_malformed_answer_never_retired_but_stream_loss_is_eligible(){
        for reply in [Reply::Http(200,"{",None),Reply::Http(200,"{}",None)]{
            let f=Fixture::start(vec![Reply::Http(200,LEASE_ADMISSION,None),reply]).await;
            let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();assert!(post(&mut s,&stop,1000).await.is_err());
            assert!(!s.can_retire_unknown());assert!(s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.is_err());
            assert_eq!(f.seen().len(),2);
        }
        let f=Fixture::start(vec![Reply::Http(200,LEASE_ADMISSION,None),Reply::Truncated,Reply::Retire(0)]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();
        assert!(err(post(&mut s,&stop,1000).await).contains("response_stream_decode"));
        assert!(s.can_retire_unknown());s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.unwrap();
        assert!(s.fresh_after_retirement(true).is_ok());assert_eq!(f.seen().len(),3);
    }
    #[tokio::test]
    async fn changed_fresh_lease_capability_stops_before_post(){
        let f=Fixture::start(vec![Reply::Http(200,LEASE_ADMISSION,None),Reply::Drop,Reply::Retire(0),Reply::Http(200,LEASE,None)]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();
        assert!(post(&mut s,&stop,1000).await.is_err());s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.unwrap();
        let mut fresh=s.fresh_after_retirement(true).unwrap();assert!(err(get(&fresh,&stop).await).contains("capability missing"));
        assert!(err(post(&mut fresh,&stop,1000).await).contains("newly authorized lease"));
        let seen=f.seen();assert_eq!(seen.len(),4);assert!(seen[1].marker_ok&&seen[2].abort_exact&&seen[3].get);
    }
    #[tokio::test]
    async fn second_unknown_never_has_third_attempt(){
        let f=Fixture::start(vec![Reply::Http(200,LEASE_ADMISSION,None),Reply::Drop,Reply::Retire(0),Reply::Http(200,LEASE_ADMISSION,None),Reply::Drop]).await;
        let mut s=f.attempt();let stop=AtomicBool::new(false);get(&s,&stop).await.unwrap();assert!(post(&mut s,&stop,1000).await.is_err());
        s.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.unwrap();
        let mut fresh=s.fresh_after_retirement(true).unwrap();get(&fresh,&stop).await.unwrap();assert!(post(&mut fresh,&stop,1000).await.is_err());
        assert!(!fresh.can_retire_unknown());assert!(fresh.retire_unknown_with_timeout(&stop,Duration::from_secs(1)).await.is_err());
        assert!(fresh.fresh_after_retirement(true).is_err());let seen=f.seen();assert_eq!(seen.len(),5);assert_ne!(seen[1].id,seen[4].id);
    }
    #[test]
    fn endpoint_validation_rejects_external_insecure_and_userinfo(){
        for u in ["http://example.invalid","https://user@example.invalid","https://user:pass@example.invalid","https://example.invalid?x=1","https://example.invalid#x"]{assert!(rust_native_url(u).is_err());}
        assert!(rust_native_url("https://example.invalid").is_ok());
        assert!(rust_native_url("http://127.0.0.1:12345").is_ok());
    }
}
