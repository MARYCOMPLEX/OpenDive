//! Async session orchestrator tying together Multi-Account CPA/Codex Pool (with auto-refresh & failover)
//! -> SkydiveRTC -> rustls Signaling -> Live Video/Audio Streaming -> Serial computer.commands Executor
//! -> Closed-loop NTP feedback.

use crate::core::accounts::{refresh_oauth_token, SharedAppState, StoredAccount};
use crate::core::recorder::{SessionMeta, SessionRecorder};
use crate::core::{auth, logx};
use crate::input::{
    build_command_results_json, now_ntp_ms, CommandAccumulator, CommandExecutor, CommandResult,
    ReadyCommand,
};
use crate::media::audio::MicStreamer;
use crate::media::capture::{self, CapturePipeline};
use crate::net::rtc::{RtcEvent, RtcPeer, RtcStats};
use crate::net::signaling::{self, SignalingError};
use crate::platform::win32;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub enum UiEvent {
    Connecting(String),
    Live {
        session_id: String,
        status: String,
    },
    ActionUpdate(String),
    AiMessage(String),
    Stats {
        rtt_ms: f64,
        frames_sent: u64,
        bytes_sent: u64,
    },
    Finished(String),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub prompt: String,
    pub model: String,
    pub reasoning: String,
    pub fps: u32,
    pub width: i32,
    pub height: i32,
    pub window_title: Option<String>,
    pub proof_file: Option<String>,
    pub save_frame: Option<String>,
    pub timeout_secs: Option<u64>,
    pub enable_mic: bool,
    pub proxy_override: Option<String>,
    pub debug_mode: bool,
    pub debug_dir: Option<String>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            model: "sd-fast".to_string(),
            reasoning: "low".to_string(),
            fps: 8,
            width: 1280,
            height: 720,
            window_title: None,
            proof_file: None,
            save_frame: None,
            timeout_secs: None,
            enable_mic: true,
            proxy_override: None,
            debug_mode: false,
            debug_dir: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionSummary {
    pub session_id: Option<String>,
    pub elapsed_s: f64,
    pub frames_pushed: u64,
    pub keyframes_pushed: u64,
    pub pli_requests: u64,
    pub rtc_stats: RtcStats,
    pub commands_executed: usize,
    pub finished: bool,
    pub error: Option<String>,
    pub debug_record_dir: Option<String>,
}

pub struct SessionHandle {
    pub stop_flag: Arc<AtomicBool>,
    pub steer_tx: mpsc::UnboundedSender<String>,
}

impl SessionHandle {
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    pub fn steer(&self, text: String) -> bool {
        self.steer_tx.send(text).is_ok()
    }
}

pub async fn run_session(
    cfg: SessionConfig,
    shared_state: Arc<SharedAppState>,
    stop_flag: Arc<AtomicBool>,
    mic_enabled: Arc<AtomicBool>,
    mic_level: Arc<std::sync::atomic::AtomicU32>,
    mut steer_rx: mpsc::UnboundedReceiver<String>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
) -> SessionSummary {
    let t_start = Instant::now();
    let mut summary = SessionSummary::default();

    let emit = |ev: UiEvent| {
        let _ = ui_tx.send(ev);
    };

    emit(UiEvent::Connecting("Loading account pool…".to_string()));
    shared_state.set_live_status("Connecting", None, None);

    // Pull candidate accounts from the managed pool, or fall back to ~/.codex/auth.json
    let (candidates, auto_refresh, proxy_override): (Vec<StoredAccount>, bool, Option<String>) = {
        let mut store = shared_state.store.lock().unwrap();
        let settings = store.settings();
        let list = store.select_candidates();
        let px = cfg.proxy_override.clone().or(settings.proxy_override);
        (list, settings.auto_refresh, px)
    };

    let fallback_auth = if candidates.is_empty() {
        match auth::load_codex_auth() {
            Ok(a) => {
                if a.is_expiring_soon(30) {
                    logx::warn("AUTH", "Codex token appears expired or expiring soon");
                }
                logx::info(
                    "AUTH",
                    &format!(
                        "Loaded ~/.codex/auth.json fallback (plan={:?})",
                        a.plan_type.as_deref().unwrap_or("unknown")
                    ),
                );
                Some(a)
            }
            Err(e) => {
                logx::error("AUTH", &e);
                emit(UiEvent::Error(e.clone()));
                shared_state.set_live_status("Error", None, None);
                summary.error = Some(e);
                return summary;
            }
        }
    } else {
        None
    };

    // Optional target window lookup (for automated isolated-desktop tests)
    let (target_hwnd, src_ox, src_oy, src_w, src_h) = if let Some(ref title) = cfg.window_title {
        let wtitle = win32::wide(title);
        let hwnd = unsafe { win32::FindWindowW(std::ptr::null(), wtitle.as_ptr()) };
        if hwnd.is_null() {
            let msg = format!("Target window not found: {}", title);
            emit(UiEvent::Error(msg.clone()));
            shared_state.set_live_status("Error", None, None);
            summary.error = Some(msg);
            return summary;
        }
        let mut r = win32::RECT::default();
        unsafe {
            win32::GetWindowRect(hwnd, &mut r);
        }
        let ww = (r.right - r.left).max(1);
        let hh = (r.bottom - r.top).max(1);
        logx::info(
            "WIN",
            &format!("Attached HWND {:p} '{}' ({}x{})", hwnd, title, ww, hh),
        );
        (Some(hwnd as usize), 0, 0, ww, hh)
    } else {
        let geo = capture::primary_monitor_geometry();
        (None, geo.origin_x, geo.origin_y, geo.width, geo.height)
    };

    // Optional full-lifecycle Debug Recorder (saves video.h264, video_frames.jsonl, audio.wav, events.jsonl, manifest.json)
    let recorder: Option<Arc<SessionRecorder>> = if cfg.debug_mode {
        let base_dir = cfg
            .debug_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                shared_state
                    .store
                    .lock()
                    .unwrap()
                    .data_dir()
                    .join("recordings")
            });
        let meta = SessionMeta {
            prompt: cfg.prompt.clone(),
            model: cfg.model.clone(),
            reasoning: cfg.reasoning.clone(),
            fps: cfg.fps,
            frame_width: cfg.width,
            frame_height: cfg.height,
            screen_origin_x: src_ox,
            screen_origin_y: src_oy,
            screen_width: src_w,
            screen_height: src_h,
            window_title: cfg.window_title.clone(),
            enable_mic: cfg.enable_mic,
            account_label: None,
            session_id: None,
        };
        match SessionRecorder::start(&base_dir, meta) {
            Ok(rec) => {
                summary.debug_record_dir = Some(rec.dir().to_string_lossy().to_string());
                rec.record_event(
                    "session.start",
                    json!({
                        "model": cfg.model,
                        "reasoning": cfg.reasoning,
                        "fps": cfg.fps,
                        "frame_size": [cfg.width, cfg.height],
                        "screen_geometry": [src_ox, src_oy, src_w, src_h],
                        "window_title": cfg.window_title,
                        "prompt": cfg.prompt,
                        "enable_mic": cfg.enable_mic,
                    }),
                );
                Some(rec)
            }
            Err(e) => {
                logx::warn("REC", &format!("Debug recorder failed to start: {}", e));
                None
            }
        }
    } else {
        None
    };

    emit(UiEvent::Connecting("Starting WebRTC…".to_string()));
    let (rtc_raw, mut rtc_rx) = match RtcPeer::new() {
        Ok(pair) => pair,
        Err(e) => {
            logx::error("RTC", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status("Error", None, None);
            summary.error = Some(e);
            return summary;
        }
    };
    let rtc = Arc::new(rtc_raw);

    // Gather ICE candidates (trigger initial offer, wait up to 1.5s)
    let _ = rtc.offer_sdp();
    let t_gather = Instant::now();
    while !rtc.shared().gather_done.load(Ordering::SeqCst)
        && t_gather.elapsed() < Duration::from_millis(1500)
        && !stop_flag.load(Ordering::Relaxed)
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let offer_sdp = match rtc.offer_sdp() {
        Ok(s) => s,
        Err(e) => {
            logx::error("RTC", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status("Error", None, None);
            summary.error = Some(e);
            return summary;
        }
    };
    let cand_count = offer_sdp.matches("a=candidate:").count();
    logx::info(
        "RTC",
        &format!("Gathered offer ({} ICE candidates)", cand_count),
    );
    if let Some(ref rec) = recorder {
        rec.record_event(
            "signaling.offer",
            json!({ "ice_candidates": cand_count, "sdp_bytes": offer_sdp.len() }),
        );
    }

    if stop_flag.load(Ordering::Relaxed) {
        emit(UiEvent::Finished("Cancelled".to_string()));
        shared_state.set_live_status("Idle", None, None);
        return summary;
    }

    // Signaling with automatic OAuth refresh & multi-account failover
    let (answer, active_acct_label) = if let Some(fb) = fallback_auth {
        emit(UiEvent::Connecting("Connecting to Skydive…".to_string()));
        match signaling::exchange_offer(
            &fb,
            &cfg.prompt,
            &offer_sdp,
            &cfg.model,
            &cfg.reasoning,
            proxy_override.as_deref(),
        )
        .await
        {
            Ok(ans) => (
                ans,
                fb.email
                    .or(fb.plan_type)
                    .unwrap_or_else(|| "codex-auth".to_string()),
            ),
            Err(e) => {
                let msg = e.message().to_string();
                logx::error("HTTP", &msg);
                emit(UiEvent::Error(msg.clone()));
                shared_state.set_live_status("Error", None, None);
                summary.error = Some(msg);
                return summary;
            }
        }
    } else {
        let mut chosen_ans = None;
        let mut chosen_label = String::new();
        let mut last_err = "No enabled accounts available".to_string();
        let total = candidates.len();

        for (idx, mut acct) in candidates.into_iter().enumerate() {
            if stop_flag.load(Ordering::Relaxed) {
                emit(UiEvent::Finished("Cancelled".to_string()));
                shared_state.set_live_status("Idle", None, None);
                return summary;
            }
            let label = acct.display_name();
            let now = auth::now_unix_secs();

            // Proactive OAuth refresh if token is expired or empty and refresh_token is available
            if auto_refresh && (acct.access_token.is_empty() || acct.is_expired(now)) {
                if let Some(ref rt) = acct.refresh_token.clone() {
                    emit(UiEvent::Connecting(format!("Refreshing {}…", label)));
                    match refresh_oauth_token(rt, proxy_override.as_deref()).await {
                        Ok((new_at, new_rt, new_id)) => {
                            if let Ok(mut store) = shared_state.store.lock() {
                                if let Ok(updated) =
                                    store.apply_refreshed_tokens(&acct.id, new_at, new_rt, new_id)
                                {
                                    acct = updated;
                                }
                            }
                        }
                        Err(re) => {
                            logx::warn(
                                "ACCT",
                                &format!("Pre-refresh failed for {}: {}", label, re),
                            );
                            if let Ok(mut store) = shared_state.store.lock() {
                                store.mark_error(&acct.id, &re);
                            }
                        }
                    }
                }
            }

            if acct.access_token.is_empty() {
                last_err = format!("Account {} has no usable access_token", label);
                continue;
            }

            let step_msg = if total > 1 {
                format!("Connecting ({}/{}: {})…", idx + 1, total, label)
            } else {
                format!("Connecting ({})…", label)
            };
            emit(UiEvent::Connecting(step_msg));
            shared_state.set_live_status("Connecting", Some(label.clone()), None);

            let codex_auth = acct.to_codex_auth();
            match signaling::exchange_offer(
                &codex_auth,
                &cfg.prompt,
                &offer_sdp,
                &cfg.model,
                &cfg.reasoning,
                proxy_override.as_deref(),
            )
            .await
            {
                Ok(ans) => {
                    if let Ok(mut store) = shared_state.store.lock() {
                        store.mark_used(&acct.id);
                    }
                    chosen_ans = Some(ans);
                    chosen_label = label;
                    break;
                }
                Err(SignalingError::AuthExpired(msg)) => {
                    logx::warn("ACCT", &format!("{} returned 401: {}", label, msg));
                    // Reactive OAuth refresh retry once on 401
                    let mut retry_ok = None;
                    if auto_refresh {
                        if let Some(ref rt) = acct.refresh_token.clone() {
                            emit(UiEvent::Connecting(format!("Refreshing {}…", label)));
                            match refresh_oauth_token(rt, proxy_override.as_deref()).await {
                                Ok((new_at, new_rt, new_id)) => {
                                    if let Ok(mut store) = shared_state.store.lock() {
                                        if let Ok(updated) = store.apply_refreshed_tokens(
                                            &acct.id, new_at, new_rt, new_id,
                                        ) {
                                            acct = updated;
                                        }
                                    }
                                    if let Ok(ans2) = signaling::exchange_offer(
                                        &acct.to_codex_auth(),
                                        &cfg.prompt,
                                        &offer_sdp,
                                        &cfg.model,
                                        &cfg.reasoning,
                                        proxy_override.as_deref(),
                                    )
                                    .await
                                    {
                                        retry_ok = Some(ans2);
                                    }
                                }
                                Err(re) => {
                                    logx::warn(
                                        "ACCT",
                                        &format!("401 refresh failed for {}: {}", label, re),
                                    );
                                }
                            }
                        }
                    }
                    if let Some(ans2) = retry_ok {
                        if let Ok(mut store) = shared_state.store.lock() {
                            store.mark_used(&acct.id);
                        }
                        chosen_ans = Some(ans2);
                        chosen_label = label;
                        break;
                    }
                    if let Ok(mut store) = shared_state.store.lock() {
                        store.mark_error(&acct.id, &msg);
                    }
                    last_err = msg;
                }
                Err(SignalingError::RateLimited(msg)) => {
                    logx::warn(
                        "ACCT",
                        &format!("{} hit HTTP 429; cooling down & failing over", label),
                    );
                    if let Ok(mut store) = shared_state.store.lock() {
                        store.mark_rate_limited(&acct.id, &msg);
                    }
                    last_err = msg;
                }
                Err(SignalingError::Other(msg)) => {
                    logx::error("HTTP", &msg);
                    if let Ok(mut store) = shared_state.store.lock() {
                        store.mark_error(&acct.id, &msg);
                    }
                    last_err = msg;
                    break;
                }
            }
        }

        match chosen_ans {
            Some(ans) => (ans, chosen_label),
            None => {
                emit(UiEvent::Error(last_err.clone()));
                shared_state.set_live_status("Error", None, None);
                summary.error = Some(last_err);
                return summary;
            }
        }
    };

    if let Some(ref rec) = recorder {
        rec.update_meta(answer.session_id.clone(), Some(active_acct_label.clone()));
        rec.record_event(
            "signaling.answer",
            json!({
                "session_id": answer.session_id,
                "account": active_acct_label,
                "sdp_bytes": answer.sdp.len(),
            }),
        );
    }

    if let Err(e) = rtc.set_answer_sdp(&answer.sdp) {
        logx::error("RTC", &e);
        emit(UiEvent::Error(e.clone()));
        shared_state.set_live_status("Error", Some(active_acct_label), None);
        summary.error = Some(e);
        return summary;
    }

    // Wait for WebRTC DataChannel session.created (up to 8s)
    let mut session_id = answer.session_id.clone();
    let mut session_created = false;
    let deadline_sc = Instant::now() + Duration::from_secs(8);
    while !session_created && Instant::now() < deadline_sc && !stop_flag.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(100), rtc_rx.recv()).await {
            Ok(Some(RtcEvent::DataMessage(txt))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    if let Some(ref rec) = recorder {
                        rec.record_event("rtc.recv", v.clone());
                    }
                    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "session.created" => {
                            session_id = v
                                .get("session")
                                .and_then(|s| s.get("id"))
                                .and_then(|i| i.as_str())
                                .map(|s| s.to_string())
                                .or(session_id);
                            session_created = true;
                            logx::info(
                                "RTC",
                                &format!(
                                    "session.created id={} (account={})",
                                    session_id.as_deref().unwrap_or("?"),
                                    active_acct_label
                                ),
                            );
                        }
                        "error" => {
                            let em = v
                                .get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(|m| m.as_str())
                                .unwrap_or("Server error");
                            let msg = format!("Session error: {}", em);
                            logx::error("RTC", &msg);
                            emit(UiEvent::Error(msg.clone()));
                            shared_state.set_live_status("Error", Some(active_acct_label), None);
                            summary.error = Some(msg);
                            return summary;
                        }
                        _ => {}
                    }
                }
            }
            Ok(Some(RtcEvent::DataChannelClosed)) | Ok(None) => {
                let msg = "WebRTC channel closed before session.created".to_string();
                logx::error("RTC", &msg);
                emit(UiEvent::Error(msg.clone()));
                shared_state.set_live_status("Error", Some(active_acct_label), None);
                summary.error = Some(msg);
                return summary;
            }
            Err(_) => {}
        }
    }
    if !session_created {
        let msg = "Timed out waiting for session.created".to_string();
        logx::error("RTC", &msg);
        emit(UiEvent::Error(msg.clone()));
        shared_state.set_live_status("Error", Some(active_acct_label), None);
        summary.error = Some(msg);
        return summary;
    }

    summary.session_id = session_id.clone();
    if let Some(ref rec) = recorder {
        rec.update_meta(session_id.clone(), Some(active_acct_label.clone()));
    }
    shared_state.set_live_status("Live", Some(active_acct_label.clone()), session_id.clone());
    emit(UiEvent::Live {
        session_id: session_id.clone().unwrap_or_default(),
        status: format!("Live · {}", active_acct_label),
    });

    // Shared cursor tracking (used in PrintWindow test mode) + inspect keyframe flag
    let cursor_ax = Arc::new(AtomicI32::new(cfg.width / 2));
    let cursor_ay = Arc::new(AtomicI32::new(cfg.height / 2));
    let force_kf = Arc::new(AtomicBool::new(false));

    let mut video = match CapturePipeline::start(
        rtc.clone(),
        cfg.width,
        cfg.height,
        cfg.fps,
        src_ox,
        src_oy,
        src_w,
        src_h,
        target_hwnd.map(|a| a as win32::HWND),
        if target_hwnd.is_some() {
            Some((cursor_ax.clone(), cursor_ay.clone()))
        } else {
            None
        },
        force_kf.clone(),
        recorder.clone(),
    ) {
        Ok(v) => v,
        Err(e) => {
            logx::error("VIDEO", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status("Error", Some(active_acct_label), None);
            summary.error = Some(e);
            return summary;
        }
    };

    let mut mic = if cfg.enable_mic {
        Some(MicStreamer::start(
            rtc.clone(),
            mic_enabled.clone(),
            mic_level.clone(),
            recorder.clone(),
        ))
    } else {
        None
    };

    // Dedicated executor worker thread so Win32 SendInput/sleeps never block the async runtime!
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Vec<ReadyCommand>>();
    let exec_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let exec_finished = Arc::new(AtomicBool::new(false));
    let exec_count_w = exec_count.clone();
    let exec_fin_w = exec_finished.clone();
    let rtc_w = rtc.clone();
    let ui_tx_w = ui_tx.clone();
    let stop_w = stop_flag.clone();
    let shared_w = shared_state.clone();
    let rec_exec = recorder.clone();
    let hwnd_addr = target_hwnd;
    let cax_w = cursor_ax.clone();
    let cay_w = cursor_ay.clone();
    let last_note = Arc::new(Mutex::new(None::<String>));
    let last_note_w = last_note.clone();
    let (fw, fh) = (cfg.width, cfg.height);

    let exec_thread = std::thread::spawn(move || {
        let mut executor = CommandExecutor::new(
            fw,
            fh,
            src_ox,
            src_oy,
            src_w,
            src_h,
            hwnd_addr.map(|a| a as win32::HWND),
            force_kf,
            stop_w.clone(),
        );
        while let Ok(batch) = cmd_rx.recv() {
            let mut results = Vec::with_capacity(batch.len());
            let mut batch_aborted = false;
            for rc in batch {
                if batch_aborted {
                    logx::info(
                        "CMD",
                        &format!(
                            "batch={} id={} -> skipped (earlier failure/interrupt)",
                            rc.batch_seq,
                            &rc.command_id[..rc.command_id.len().min(14)],
                        ),
                    );
                    if let Some(ref rec) = rec_exec {
                        rec.record_event(
                            "cmd.exec",
                            json!({
                                "batch_seq": rc.batch_seq,
                                "command_id": rc.command_id,
                                "command": rc.command,
                                "status": "skipped",
                            }),
                        );
                    }
                    results.push(CommandResult {
                        command_id: rc.command_id,
                        status: "skipped",
                        timestamp: None,
                        code: None,
                        output: None,
                    });
                    continue;
                }
                let cursor_before = [executor.cur_x, executor.cur_y];
                let outcome = executor.execute(&rc.command);
                let cursor_after = [executor.cur_x, executor.cur_y];
                cax_w.store(executor.cur_x, Ordering::Relaxed);
                cay_w.store(executor.cur_y, Ordering::Relaxed);
                exec_count_w.fetch_add(1, Ordering::Relaxed);
                let ts = if outcome.status == "succeeded" {
                    Some(now_ntp_ms())
                } else {
                    None
                };
                logx::info(
                    "CMD",
                    &format!(
                        "batch={} id={} -> {} [{}]",
                        rc.batch_seq,
                        &rc.command_id[..rc.command_id.len().min(14)],
                        outcome.summary,
                        outcome.status
                    ),
                );
                if let Some(ref rec) = rec_exec {
                    rec.record_event(
                        "cmd.exec",
                        json!({
                            "batch_seq": rc.batch_seq,
                            "command_id": rc.command_id,
                            "command": rc.command,
                            "cursor_before": cursor_before,
                            "cursor_after": cursor_after,
                            "status": outcome.status,
                            "summary": outcome.summary,
                            "code": outcome.code,
                            "output": outcome.output,
                            "timestamp_ntp_ms": ts,
                        }),
                    );
                }
                if let Some(note) = outcome.ui_note.clone() {
                    if let Ok(mut g) = last_note_w.lock() {
                        *g = Some(note.clone());
                    }
                    shared_w.update_live_metrics(None, Some(note.clone()));
                    let _ = ui_tx_w.send(UiEvent::AiMessage(note));
                } else if !outcome.summary.ends_with("()") {
                    shared_w.update_live_metrics(None, Some(outcome.summary.clone()));
                    let _ = ui_tx_w.send(UiEvent::ActionUpdate(outcome.summary.clone()));
                }
                let failed_or_interrupted =
                    outcome.status == "failed" || outcome.status == "interrupted";
                results.push(CommandResult {
                    command_id: rc.command_id,
                    status: outcome.status,
                    timestamp: ts,
                    code: outcome.code,
                    output: outcome.output,
                });
                if failed_or_interrupted {
                    // Official Skydive contract: clear all held keys/buttons & skip remaining lines.
                    executor.release_all();
                    batch_aborted = true;
                    continue;
                }
                if outcome.finish {
                    exec_fin_w.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(55));
            }
            if !results.is_empty() {
                let ack = build_command_results_json(&results);
                let ok = rtc_w.send_json(&ack);
                if let Some(ref rec) = rec_exec {
                    if let Ok(v) = serde_json::from_str::<Value>(&ack) {
                        rec.record_event("rtc.send", json!({ "ok": ok, "payload": v }));
                    }
                }
                logx::info(
                    "RTC",
                    &format!(
                        "SENT computer.command.results ({} cmds, ok={})",
                        results.len(),
                        ok
                    ),
                );
            }
        }
        executor.release_all();
    });

    let mut accumulator = CommandAccumulator::default();
    let mut stats_tick = tokio::time::interval(Duration::from_secs(2));
    stats_tick.tick().await;
    let deadline = cfg
        .timeout_secs
        .map(|s| Instant::now() + Duration::from_secs(s));

    while !stop_flag.load(Ordering::Relaxed)
        && !exec_finished.load(Ordering::Relaxed)
        && !rtc.shared().closed.load(Ordering::Relaxed)
    {
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                logx::info("SESSION", "Timeout reached");
                break;
            }
        }

        // Optional automated proof check
        if let Some(ref pf) = cfg.proof_file {
            if let Ok(raw) = std::fs::read_to_string(pf) {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v.get("verified").and_then(|b| b.as_bool()) == Some(true) {
                        logx::info("APP", "Proof verified=true! Observing final state for 2s…");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        exec_finished.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
        }

        tokio::select! {
            _ = stats_tick.tick() => {
                rtc.request_stats();
                let st = rtc.stats();
                if let Some(ref rec) = recorder {
                    rec.record_event(
                        "rtc.stats",
                        json!({
                            "rtt_ms": st.rtt_ms,
                            "frames_sent": st.frames_sent,
                            "bytes_sent": st.bytes_sent,
                            "packets_sent": st.packets_sent,
                        }),
                    );
                }
                shared_state.update_live_metrics(Some(st.rtt_ms), None);
                emit(UiEvent::Stats {
                    rtt_ms: st.rtt_ms,
                    frames_sent: st.frames_sent,
                    bytes_sent: st.bytes_sent,
                });
            }
            steer_opt = steer_rx.recv() => {
                if let Some(text) = steer_opt {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        let msg_val = json!({
                            "type": "input.text.append",
                            "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
                            "source": "typed",
                            "text": trimmed,
                        });
                        let msg = msg_val.to_string();
                        let ok = rtc.send_json(&msg);
                        if let Some(ref rec) = recorder {
                            rec.record_event("rtc.send", json!({ "ok": ok, "payload": msg_val }));
                        }
                        logx::info("STEER", &format!("Sent steering text ({} chars, ok={})", trimmed.len(), ok));
                        emit(UiEvent::ActionUpdate(format!("Sent: {}", trimmed)));
                    }
                }
            }
            ev_opt = tokio::time::timeout(Duration::from_millis(120), rtc_rx.recv()) => {
                match ev_opt {
                    Ok(Some(RtcEvent::DataMessage(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            if let Some(ref rec) = recorder {
                                rec.record_event("rtc.recv", v.clone());
                            }
                            match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                "computer.commands" => {
                                    let ready = accumulator.ingest(&v);
                                    if !ready.is_empty() {
                                        let _ = cmd_tx.send(ready);
                                    }
                                }
                                "error" => {
                                    let em = v
                                        .get("error")
                                        .and_then(|e| e.get("message"))
                                        .and_then(|m| m.as_str())
                                        .unwrap_or("Unknown error");
                                    logx::warn("RTC", &format!("Server error: {}", em));
                                    emit(UiEvent::ActionUpdate(format!("Err: {}", em)));
                                }
                                "computer.inspect.started" => {
                                    logx::info("RTC", "computer.inspect.started");
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Some(RtcEvent::DataChannelClosed)) | Ok(None) => {
                        logx::info("RTC", "DataChannel closed");
                        break;
                    }
                    Err(_) => {}
                }
            }
        }
    }

    drop(cmd_tx);
    let _ = exec_thread.join();

    if let Some(ref save_path) = cfg.save_frame {
        match video.save_last_frame_png(save_path) {
            Ok(_) => logx::info("VIDEO", &format!("Saved snapshot -> {}", save_path)),
            Err(e) => logx::warn("VIDEO", &format!("Failed saving snapshot: {}", e)),
        }
    }

    rtc.request_stats();
    tokio::time::sleep(Duration::from_millis(260)).await;
    let final_stats = rtc.stats();
    if let Some(mut m) = mic.take() {
        m.stop();
    }
    video.stop();

    summary.elapsed_s = t_start.elapsed().as_secs_f64();
    summary.frames_pushed = video.frames_pushed.load(Ordering::Relaxed);
    summary.keyframes_pushed = video.keyframes_pushed.load(Ordering::Relaxed);
    summary.pli_requests = video.pli_requests.load(Ordering::Relaxed);
    summary.rtc_stats = final_stats;
    summary.commands_executed = exec_count.load(Ordering::Relaxed);
    summary.finished = exec_finished.load(Ordering::Relaxed);

    if let Some(ref rec) = recorder {
        rec.record_event(
            "session.end",
            json!({
                "elapsed_s": (summary.elapsed_s * 100.0).round() / 100.0,
                "frames_pushed": summary.frames_pushed,
                "keyframes_pushed": summary.keyframes_pushed,
                "pli_requests": summary.pli_requests,
                "commands_executed": summary.commands_executed,
                "finished": summary.finished,
                "error": summary.error,
            }),
        );
        rec.finalize(json!({
            "session_id": summary.session_id,
            "elapsed_s": (summary.elapsed_s * 100.0).round() / 100.0,
            "frames_pushed": summary.frames_pushed,
            "keyframes_pushed": summary.keyframes_pushed,
            "pli_requests": summary.pli_requests,
            "rtc_frames_sent": summary.rtc_stats.frames_sent,
            "rtc_bytes_sent": summary.rtc_stats.bytes_sent,
            "rtc_rtt_ms": (summary.rtc_stats.rtt_ms * 10.0).round() / 10.0,
            "commands_executed": summary.commands_executed,
            "finished": summary.finished,
            "error": summary.error,
        }));
    }

    if summary.finished {
        shared_state.set_live_status("Done", None, None);
        emit(UiEvent::Finished("Done".to_string()));
    } else if stop_flag.load(Ordering::Relaxed) {
        shared_state.set_live_status("Stopped", None, None);
        emit(UiEvent::Finished("Stopped".to_string()));
    } else {
        shared_state.set_live_status("Disconnected", None, None);
        emit(UiEvent::Finished("Disconnected".to_string()));
    }
    summary
}
