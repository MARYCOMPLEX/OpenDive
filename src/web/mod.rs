//! Zero-dependency embedded local HTTP/1.1 Management Panel server (`127.0.0.1`).
//! Provides CPA-style credential import, multi-account pool management, live quota checks,
//! OAuth refresh, runtime settings, and redacted log inspection.

use crate::core::accounts::{check_wham_usage, refresh_oauth_token, AppSettings, SharedAppState};
use crate::core::logx;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PANEL_HTML: &str = include_str!("panel.html");
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

pub async fn start_panel_server(
    state: Arc<SharedAppState>,
    preferred_port: u16,
) -> Result<String, String> {
    let listener = match TcpListener::bind(("127.0.0.1", preferred_port)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("Failed binding local management server: {}", e))?,
    };
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed reading listener address: {}", e))?
        .port();
    let url = format!("http://127.0.0.1:{}", port);
    if let Ok(mut g) = state.panel_url.lock() {
        *g = Some(url.clone());
    }
    logx::info("WEB", &format!("Management panel listening at {}", url));

    let state_loop = state.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _addr)) => {
                    let st = state_loop.clone();
                    tokio::spawn(async move {
                        let _ = handle_connection(stream, st).await;
                    });
                }
                Err(e) => {
                    logx::warn("WEB", &format!("Accept error: {}", e));
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    });

    Ok(url)
}

pub fn open_in_browser(url: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

struct HttpRequest {
    method: String,
    path: String,
    host: Option<String>,
    origin: Option<String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, ()> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end;

    loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err(());
        }
    }

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.lines();
    let req_line = lines.next().ok_or(())?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or(())?.to_string();
    let raw_target = parts.next().ok_or(())?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_string();

    let mut content_len = 0usize;
    let mut host = None;
    let mut origin = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match kl.as_str() {
                "content-length" => content_len = val.parse::<usize>().unwrap_or(0),
                "host" => host = Some(val.to_string()),
                "origin" => origin = Some(val.to_string()),
                _ => {}
            }
        }
    }
    if content_len > MAX_BODY_BYTES {
        return Err(());
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_len);
    if buf.len() > body_start {
        body.extend_from_slice(&buf[body_start..]);
    }
    while body.len() < content_len {
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        if n == 0 {
            break;
        }
        let need = (content_len - body.len()).min(n);
        body.extend_from_slice(&chunk[..need]);
    }
    body.truncate(content_len);

    Ok(HttpRequest {
        method,
        path,
        host,
        origin,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn is_valid_local_host(host: Option<&str>) -> bool {
    let Some(h) = host else {
        return true;
    };
    let h = h.to_ascii_lowercase();
    h == "127.0.0.1"
        || h.starts_with("127.0.0.1:")
        || h == "localhost"
        || h.starts_with("localhost:")
}

fn is_valid_local_origin(origin: Option<&str>) -> bool {
    let Some(o) = origin else {
        return true;
    };
    let o = o.to_ascii_lowercase();
    o.starts_with("http://127.0.0.1:")
        || o.starts_with("http://localhost:")
        || o == "http://127.0.0.1"
        || o == "http://localhost"
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) {
    let header = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Connection: close\r\n\r\n",
        status,
        reason,
        content_type,
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

async fn write_json(stream: &mut TcpStream, status: u16, value: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(
        stream,
        status,
        reason,
        "application/json; charset=utf-8",
        &bytes,
    )
    .await;
}

#[derive(Deserialize)]
struct ImportFileEntry {
    name: String,
    content: String,
}

#[derive(Deserialize)]
struct ImportPayload {
    raw: Option<String>,
    source: Option<String>,
    files: Option<Vec<ImportFileEntry>>,
}

#[derive(Deserialize)]
struct ScanPayload {
    custom_dir: Option<String>,
}

#[derive(Deserialize)]
struct TogglePayload {
    enabled: bool,
}

async fn handle_connection(mut stream: TcpStream, state: Arc<SharedAppState>) -> Result<(), ()> {
    let req = read_http_request(&mut stream).await?;

    if !is_valid_local_host(req.host.as_deref()) || !is_valid_local_origin(req.origin.as_deref()) {
        write_json(
            &mut stream,
            403,
            &json!({ "error": "Forbidden host/origin" }),
        )
        .await;
        return Ok(());
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/management.html") | ("GET", "/index.html") => {
            write_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                PANEL_HTML.as_bytes(),
            )
            .await;
        }
        ("GET", "/api/overview") => {
            let payload = {
                let store = state.store.lock().unwrap();
                let live = state.live.lock().unwrap().clone();
                let panel_url = state.panel_url();
                json!({
                    "panel_url": panel_url,
                    "data_dir": store.data_dir().to_string_lossy(),
                    "live": live,
                    "settings": store.settings(),
                    "accounts": store.list_public(),
                })
            };
            write_json(&mut stream, 200, &payload).await;
        }
        ("POST", "/api/accounts/import") => {
            let parsed: Result<ImportPayload, _> = serde_json::from_slice(&req.body);
            match parsed {
                Ok(p) => {
                    let (total, accounts) = {
                        let mut total = crate::core::accounts::ImportSummary::default();
                        let mut store = state.store.lock().unwrap();
                        if let Some(files) = p.files {
                            for f in files {
                                let src = format!("file:{}", f.name);
                                let sub = store.import_raw_text(&f.content, &src);
                                total.imported += sub.imported;
                                total.updated += sub.updated;
                                total.skipped += sub.skipped;
                                for w in sub.warnings {
                                    total.warnings.push(format!("{}: {}", f.name, w));
                                }
                            }
                        }
                        if let Some(raw) = p.raw.filter(|s| !s.trim().is_empty()) {
                            let src = p.source.unwrap_or_else(|| "paste".to_string());
                            let sub = store.import_raw_text(&raw, &src);
                            total.imported += sub.imported;
                            total.updated += sub.updated;
                            total.skipped += sub.skipped;
                            total.warnings.extend(sub.warnings);
                        }
                        let accounts = store.list_public();
                        (total, accounts)
                    };
                    write_json(
                        &mut stream,
                        200,
                        &json!({ "summary": total, "accounts": accounts }),
                    )
                    .await;
                }
                Err(e) => {
                    write_json(
                        &mut stream,
                        400,
                        &json!({ "error": format!("Invalid request body: {}", e) }),
                    )
                    .await;
                }
            }
        }
        ("POST", "/api/accounts/scan") => {
            let payload: ScanPayload =
                serde_json::from_slice(&req.body).unwrap_or(ScanPayload { custom_dir: None });
            let (summary, accounts) = {
                let mut store = state.store.lock().unwrap();
                let s = store.scan_local_credentials(payload.custom_dir.as_deref());
                let a = store.list_public();
                (s, a)
            };
            write_json(
                &mut stream,
                200,
                &json!({ "summary": summary, "accounts": accounts }),
            )
            .await;
        }
        ("POST", "/api/accounts/check-all") => {
            let ids: Vec<String> = {
                let store = state.store.lock().unwrap();
                store
                    .list_public()
                    .into_iter()
                    .filter(|a| a.enabled)
                    .map(|a| a.id)
                    .collect()
            };
            let mut checked = 0usize;
            let mut errors = Vec::new();
            for id in ids {
                match check_single_account(&state, &id).await {
                    Ok(_) => checked += 1,
                    Err(e) => errors.push(format!("{}: {}", id, e)),
                }
            }
            let accounts = state.store.lock().unwrap().list_public();
            write_json(
                &mut stream,
                200,
                &json!({ "checked": checked, "errors": errors, "accounts": accounts }),
            )
            .await;
        }
        ("POST", "/api/settings") => match serde_json::from_slice::<AppSettings>(&req.body) {
            Ok(next) => {
                let res = state.store.lock().unwrap().update_settings(next);
                match res {
                    Ok(saved) => write_json(&mut stream, 200, &json!({ "settings": saved })).await,
                    Err(e) => write_json(&mut stream, 500, &json!({ "error": e })).await,
                }
            }
            Err(e) => {
                write_json(
                    &mut stream,
                    400,
                    &json!({ "error": format!("Invalid settings JSON: {}", e) }),
                )
                .await;
            }
        },
        ("GET", "/api/logs") => {
            let raw = std::fs::read_to_string(logx::log_path()).unwrap_or_default();
            let lines: Vec<&str> = raw.lines().rev().take(120).collect();
            let tail: String = lines.into_iter().rev().collect::<Vec<&str>>().join("\n");
            write_json(
                &mut stream,
                200,
                &json!({ "path": logx::log_path(), "tail": tail }),
            )
            .await;
        }
        (method, path) if path.starts_with("/api/accounts/") => {
            let rest = &path["/api/accounts/".len()..];
            let mut segs = rest.split('/');
            let id = segs.next().unwrap_or("");
            let action = segs.next();
            if id.is_empty() {
                write_json(&mut stream, 404, &json!({ "error": "Missing account id" })).await;
                return Ok(());
            }

            match (method, action) {
                ("DELETE", None) => {
                    let res = {
                        let mut store = state.store.lock().unwrap();
                        store.delete_account(id).map(|_| store.list_public())
                    };
                    match res {
                        Ok(accounts) => {
                            write_json(&mut stream, 200, &json!({ "accounts": accounts })).await
                        }
                        Err(e) => write_json(&mut stream, 404, &json!({ "error": e })).await,
                    }
                }
                ("POST", Some("activate")) => {
                    let res = {
                        let mut store = state.store.lock().unwrap();
                        store.set_active(id).map(|_| store.list_public())
                    };
                    match res {
                        Ok(accounts) => {
                            write_json(&mut stream, 200, &json!({ "accounts": accounts })).await
                        }
                        Err(e) => write_json(&mut stream, 404, &json!({ "error": e })).await,
                    }
                }
                ("POST", Some("toggle")) => {
                    match serde_json::from_slice::<TogglePayload>(&req.body) {
                        Ok(t) => {
                            let res = {
                                let mut store = state.store.lock().unwrap();
                                store
                                    .set_enabled(id, t.enabled)
                                    .map(|_| store.list_public())
                            };
                            match res {
                                Ok(accounts) => {
                                    write_json(&mut stream, 200, &json!({ "accounts": accounts }))
                                        .await
                                }
                                Err(e) => {
                                    write_json(&mut stream, 404, &json!({ "error": e })).await
                                }
                            }
                        }
                        Err(e) => {
                            write_json(&mut stream, 400, &json!({ "error": e.to_string() })).await;
                        }
                    }
                }
                ("POST", Some("refresh")) => match refresh_single_account(&state, id).await {
                    Ok(_) => {
                        let accounts = state.store.lock().unwrap().list_public();
                        write_json(&mut stream, 200, &json!({ "accounts": accounts })).await;
                    }
                    Err(e) => write_json(&mut stream, 400, &json!({ "error": e })).await,
                },
                ("POST", Some("check")) => match check_single_account(&state, id).await {
                    Ok(_) => {
                        let accounts = state.store.lock().unwrap().list_public();
                        write_json(&mut stream, 200, &json!({ "accounts": accounts })).await;
                    }
                    Err(e) => {
                        let accounts = state.store.lock().unwrap().list_public();
                        write_json(
                            &mut stream,
                            400,
                            &json!({ "error": e, "accounts": accounts }),
                        )
                        .await;
                    }
                },
                _ => {
                    write_json(&mut stream, 404, &json!({ "error": "Unknown route" })).await;
                }
            }
        }
        _ => {
            write_json(&mut stream, 404, &json!({ "error": "Not Found" })).await;
        }
    }

    Ok(())
}

async fn refresh_single_account(state: &Arc<SharedAppState>, id: &str) -> Result<(), String> {
    let (rt, proxy_override) = {
        let store = state.store.lock().unwrap();
        let acct = store
            .get_account(id)
            .ok_or_else(|| "Account not found".to_string())?;
        let rt = acct
            .refresh_token
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "This account does not contain a refresh_token".to_string())?;
        (rt, store.settings().proxy_override)
    };

    match refresh_oauth_token(&rt, proxy_override.as_deref()).await {
        Ok((new_at, new_rt, new_id)) => {
            let mut store = state.store.lock().unwrap();
            store.apply_refreshed_tokens(id, new_at, new_rt, new_id)?;
            Ok(())
        }
        Err(e) => {
            if let Ok(mut store) = state.store.lock() {
                store.mark_error(id, &e);
            }
            Err(e)
        }
    }
}

async fn check_single_account(state: &Arc<SharedAppState>, id: &str) -> Result<(), String> {
    let (mut acct, auto_refresh, proxy_override) = {
        let store = state.store.lock().unwrap();
        let a = store
            .get_account(id)
            .ok_or_else(|| "Account not found".to_string())?;
        let st = store.settings();
        (a, st.auto_refresh, st.proxy_override)
    };

    if acct.access_token.is_empty() && auto_refresh && acct.refresh_token.is_some() {
        refresh_single_account(state, id).await?;
        acct = state
            .store
            .lock()
            .unwrap()
            .get_account(id)
            .ok_or_else(|| "Account not found".to_string())?;
    }

    match check_wham_usage(&acct.to_codex_auth(), proxy_override.as_deref()).await {
        Ok(res) => {
            let mut store = state.store.lock().unwrap();
            store.apply_quota(id, res.quota, res.plan_type, res.email, res.account_id)?;
            Ok(())
        }
        Err((401, msg)) if auto_refresh && acct.refresh_token.is_some() => {
            logx::info("ACCT", &format!("401 on usage check ({}), refreshing…", id));
            refresh_single_account(state, id).await?;
            let updated = state
                .store
                .lock()
                .unwrap()
                .get_account(id)
                .ok_or_else(|| "Account not found".to_string())?;
            match check_wham_usage(&updated.to_codex_auth(), proxy_override.as_deref()).await {
                Ok(res) => {
                    let mut store = state.store.lock().unwrap();
                    store.apply_quota(id, res.quota, res.plan_type, res.email, res.account_id)?;
                    Ok(())
                }
                Err((_, e2)) => {
                    if let Ok(mut store) = state.store.lock() {
                        store.mark_error(id, &e2);
                    }
                    Err(format!("{} (after refresh: {})", msg, e2))
                }
            }
        }
        Err((429, msg)) => {
            if let Ok(mut store) = state.store.lock() {
                store.mark_rate_limited(id, &msg);
            }
            Err(msg)
        }
        Err((_, msg)) => {
            if let Ok(mut store) = state.store.lock() {
                store.mark_error(id, &msg);
            }
            Err(msg)
        }
    }
}
