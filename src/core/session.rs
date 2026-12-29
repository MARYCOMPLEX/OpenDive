//! Async session orchestrator tying together Multi-Account CPA/Codex Pool (with auto-refresh & failover)
//! -> SkydiveRTC -> rustls Signaling -> Live Video/Audio Streaming -> Serial computer.commands Executor
//! -> Closed-loop NTP feedback.

use crate::core::accounts::{refresh_oauth_token, SharedAppState, StoredAccount};
use crate::core::recorder::{SessionMeta, SessionRecorder};
use crate::core::{auth, logx};
use crate::input::{
    build_command_results_json, now_ntp_ms, snapshot_desktop_context,
    CommandAccumulator, CommandExecutor, CommandResult, ReadyCommand,
};
use crate::media::audio::{MicStreamer, VoiceCommandListener};
use crate::input::protocol::{build_input_nack_for_turn,parse_terminal_notice,ExecOutcome,FinishKey,FinishGate,FinishResolution,TERMINAL_CAP,DELIVERY_CAP,BatchDeliveryLedger};
use crate::media::capture::{self, CapturePipeline, SingleFrameCapturer};
use crate::media::frame_authority::FrameAuthority;
use crate::media::source_roi::RoiAuthority;
use crate::net::lora;
use crate::net::rtc::{RtcEvent, RtcPeer, RtcStats};
use crate::net::signaling::{self, SignalingError};
use crate::platform::win32;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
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
    TaskLabel(String),
    SafetyChecking(bool),
    SafetyBlocked(String),
    ActionUpdate(String),
    AiMessage(String),
    TerminalNotice{message:String,received:Arc<AtomicBool>},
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
    pub backend_mode: String,
    pub lora_endpoint: Option<String>,
    pub lora_api_key: Option<String>,
    pub lora_max_steps: u32,
    pub lora_step_delay_ms: u64,
    /// Optional WAV file path for automated headless Omni voice control testing.
    pub audio_file: Option<String>,
    /// Interactive floating-pill UI session (supports standby on empty prompt & multi-task steering).
    pub interactive: bool,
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
            backend_mode: "openai_skydive".to_string(),
            lora_endpoint: None,
            lora_api_key: None,
            lora_max_steps: 20,
            lora_step_delay_ms: 650,
            audio_file: None,
            interactive: false,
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

async fn gather_verified_native_peer(leases:Vec<crate::net::rtc::TurnLease>,stop:&AtomicBool,emit:&impl Fn(UiEvent))->Result<(RtcPeer,mpsc::UnboundedReceiver<RtcEvent>),String>{
    let mut result=Err("No relay ICE candidate became ready".to_owned());
    // Each failure is before any offer POST; the old peer is closed before a fresh attempt.
    for (attempt,lease) in leases.into_iter().enumerate(){
        if stop.load(Ordering::Relaxed){break}
        emit(UiEvent::Connecting("Gathering verified relay ICE candidates…".to_string()));
        match RtcPeer::new_rust(lease){
            Ok((p,r))=>{
                let t=Instant::now();
                while !p.shared().gather_done.load(Ordering::Acquire)&&!p.shared().closed.load(Ordering::Acquire)&&t.elapsed()<Duration::from_secs(19)&&!stop.load(Ordering::Relaxed){
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                let gathered=p.shared().gather_done.load(Ordering::Acquire)&&p.offer_sdp().is_ok();
                logx::info("RTC",&format!("Native RTC stage=ice_gather attempt={} elapsed_ms={} outcome={}",attempt+1,t.elapsed().as_millis(),if gathered{"relay_ready"}else if stop.load(Ordering::Acquire){"cancelled"}else{"relay_unavailable"}));
                if gathered{result=Ok((p,r));break}
                result=Err(p.shared().failure().unwrap_or_else(||"Relay candidate unavailable".to_owned()));drop(p);
            }
            Err(e)=>result=Err(e),
        }
    } result
}

fn fresh_ice_offer_identity(old:&str,new:&str)->bool{
    fn vals<'a>(s:&'a str,key:&str)->Vec<&'a str>{s.lines().filter_map(|x|x.strip_prefix(key)).filter(|x|!x.trim().is_empty()).collect()}
    old!=new&&["a=ice-ufrag:","a=ice-pwd:"].into_iter().all(|key|{
        let a=vals(old,key);let b=vals(new,key);!a.is_empty()&&!b.is_empty()&&a.iter().all(|x|!b.contains(x))
    })
}
#[cfg(test)]
#[test]
fn native_signaling_fresh_ice_offer_identity(){
    let old="v=0\r\na=ice-ufrag:old\r\na=ice-pwd:old-secret\r\n";
    let new="v=0\r\na=ice-ufrag:new\r\na=ice-pwd:new-secret\r\n";
    assert!(fresh_ice_offer_identity(old,new));
    assert!(!fresh_ice_offer_identity(old,old));
    assert!(!fresh_ice_offer_identity(old,&new.replace("new-secret","old-secret")));
    assert!(!fresh_ice_offer_identity(old,"v=0\r\na=ice-ufrag:new\r\n"));
}
// This path runs only before the first answer is applied and before video/audio/action workers.
async fn recover_unknown_native_admission(
    previous:&RtcPeer,signal:&mut signaling::NativeSignaling,old_offer:&str,
    cfg:&SessionConfig,stop:&AtomicBool,steer_rx:&mut mpsc::UnboundedReceiver<String>,emit:&impl Fn(UiEvent)
)->Option<Result<(RtcPeer,mpsc::UnboundedReceiver<RtcEvent>,signaling::SignalingAnswer),SignalingError>>{
    if stop.load(Ordering::Acquire)||!steer_rx.is_empty()||!signal.can_retire_unknown(){return None}
    Some(async {
        let close_started=Instant::now();
        let local_close_proven=previous.close_for_retry();
        logx::info("RTC",&format!("Native RTC stage=local_peer_close elapsed_ms={} outcome={}",close_started.elapsed().as_millis(),if local_close_proven{"closed_and_joined"}else{"unproved"}));
        if !local_close_proven{return Err(SignalingError::Other("Native signaling recovery stopped: local peer close unproved".into()))}
        if stop.load(Ordering::Acquire)||!steer_rx.is_empty(){return Err(SignalingError::Other("Native signaling recovery cancelled or superseded".into()))}
        signal.retire_unknown_offer(stop).await?;
        let mut fresh=signal.fresh_after_retirement(local_close_proven)?;
        emit(UiEvent::Connecting("Previous signaling admission safely retired; reconnecting once".into()));
        for _ in 0..20{
            if stop.load(Ordering::Acquire)||!steer_rx.is_empty(){return Err(SignalingError::Other("Native signaling recovery cancelled or superseded".into()))}
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let leases=fresh.fetch_turn_leases(stop).await?;
        if leases.is_empty(){return Err(SignalingError::Other("Native signaling recovery requires fresh relay lease".into()))}
        let (p,r)=gather_verified_native_peer(leases,stop,emit).await.map_err(SignalingError::Other)?;
        let offer=p.offer_sdp().map_err(SignalingError::Other)?;
        if !fresh_ice_offer_identity(old_offer,&offer){return Err(SignalingError::Other("Native signaling recovery ICE credential identity was not fresh".into()))}
        logx::info("RTC",&format!("Native RTC stage=fresh_offer relay_candidates={} sdp_bytes={}",offer.matches("a=candidate:").count(),offer.len()));
        if stop.load(Ordering::Acquire)||!steer_rx.is_empty(){return Err(SignalingError::Other("Native signaling recovery cancelled or superseded".into()))}
        let answer=fresh.exchange_offer_once(&cfg.prompt,&offer,&cfg.model,&cfg.reasoning,stop).await?;
        // No answer is applied if a new human instruction arrived while the offer was in flight.
        if stop.load(Ordering::Acquire)||!steer_rx.is_empty(){return Err(SignalingError::Other("Native signaling recovery superseded before answer application".into()))}
        Ok((p,r,answer))
    }.await)
}

// This optional server acknowledgement is diagnostic only, never an action gate.
fn ready_ack_matches(expected:&Value,event:&Value)->bool{
 event["type"]=="computer.protocol.ready.ack"&&event["status"]=="accepted"
 &&event["event_id"].as_str().is_some_and(|v|!v.is_empty()&&v.len()<=128)
 &&["session_id","capability","frame_capability","roi_capability","terminal_capability","delivery_capability"].into_iter().all(|k|expected.get(k)==event.get(k))
}
fn log_audio_observation(rtc:&RtcPeer,mic:Option<crate::media::audio::MicObservationStats>,phase:&str){
 if let Some(stats)=rtc.audio_transport_stats(){
  logx::info("AUDIO",&format!("Audio delivery diagnostic phase={} {}",phase,json!({"transport":stats,"capture":mic,"rtc_audio_ready":rtc.audio_ready()})));
 }
}
#[cfg(test)]
#[test]
fn audio_observability_ready_ack_exact_diagnostic_only(){
 let q=json!({"type":"computer.protocol.ready","session_id":"local","capability":"epoch","frame_capability":"frame","roi_capability":"roi","terminal_capability":"terminal"});
 let mut v=q.clone();v["type"]=json!("computer.protocol.ready.ack");v["status"]=json!("accepted");v["event_id"]=json!("evt1");
 assert!(ready_ack_matches(&q,&v));
 for (k,other) in [("session_id",json!("different")),("terminal_capability",json!("bad")),("roi_capability",Value::Null),("status",json!("failed")),("event_id",json!(""))]{
  let mut bad=v.clone();bad[k]=other;assert!(!ready_ack_matches(&q,&bad));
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

    if cfg.backend_mode == "custom_lora" {
        return run_lora_session(
            cfg,
            shared_state,
            stop_flag,
            mic_enabled,
            mic_level,
            steer_rx,
            ui_tx,
        )
        .await;
    }

    let emit = |ev: UiEvent| {
        let _ = ui_tx.send(ev);
    };

    let is_custom_webrtc = cfg.backend_mode == "webrtc_lora";

    emit(UiEvent::Connecting(if is_custom_webrtc {
        "Preparing native WebRTC…".to_string()
    } else {
        "Loading account pool…".to_string()
    }));
    shared_state.set_live_status("Connecting", None, None);

    // Pull candidate accounts from the managed pool (only needed for official OpenAI Skydive)
    let (candidates, auto_refresh, proxy_override, custom_rtc_ep, custom_rtc_key): (
        Vec<StoredAccount>,
        bool,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = {
        let mut store = shared_state.store.lock().unwrap();
        let settings = store.settings();
        let list = if is_custom_webrtc {
            Vec::new()
        } else {
            store.select_candidates()
        };
        let px = cfg.proxy_override.clone().or(settings.proxy_override);
        let ep = cfg.lora_endpoint.clone().or(settings.lora_endpoint);
        let key = cfg.lora_api_key.clone().or(settings.lora_api_key);
        (list, settings.auto_refresh, px, ep, key)
    };

    let fallback_auth = if is_custom_webrtc {
        if custom_rtc_ep
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            let msg = "请在管理面板填写自建 WebRTC 服务地址（例如 https://xxx.trycloudflare.com）".to_string();
            logx::error("RTC", &msg);
            emit(UiEvent::Error(msg.clone()));
            shared_state.set_live_status("Error", None, None);
            summary.error = Some(msg);
            return summary;
        }
        None
    } else if candidates.is_empty() {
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
    let mut rust_custom=is_custom_webrtc && custom_rtc_key.as_deref().is_some_and(|k|!k.trim().is_empty()) && custom_rtc_ep.as_deref().is_some_and(|e|!e.trim().to_ascii_lowercase().starts_with("http://")) && std::env::var("OPENDIVE_CUSTOM_RTC_BACKEND").ok().as_deref()!=Some("legacy-dll");
    let mut native_signal=None;
    let pair=if rust_custom {
        emit(UiEvent::Connecting("Authorizing relay transport…".to_string()));
        let leases=match signaling::NativeSignaling::new(custom_rtc_ep.as_deref().unwrap_or_default(),custom_rtc_key.as_deref(),proxy_override.as_deref()){
            Ok(signal)=>{let result=signal.fetch_turn_leases(&stop_flag).await;native_signal=Some(signal);result}
            Err(e)=>Err(e),
        };
        match leases{
            Ok(leases) if leases.is_empty()=>{rust_custom=false;RtcPeer::new()}
            Ok(leases)=>{
                gather_verified_native_peer(leases,&stop_flag,&emit).await
            }
            Err(e)=>Err(e.message().to_owned()),
        }
    }else{RtcPeer::new()};
    let (rtc_raw, mut rtc_rx) = match pair {
        Ok(pair) => pair,
        Err(e) => {
            logx::error("RTC", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status("Error", None, None);
            summary.error = Some(e);
            return summary;
        }
    };
    let mut rtc = Arc::new(rtc_raw);

    // Legacy official DLL gathers as before; native already has complete authenticated relay offer.
    if !rust_custom {
    let _ = rtc.offer_sdp();
    let t_gather = Instant::now();
    while !rtc.shared().gather_done.load(Ordering::SeqCst)
        && t_gather.elapsed() < Duration::from_millis(1500)
        && !stop_flag.load(Ordering::Relaxed)
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

    // Signaling: either custom native WebRTC `/realtime/sd` or OpenAI Codex multi-account pool
    let mut fresh_signaling_recovered=false;
    let (answer, active_acct_label) = if is_custom_webrtc {
        let ep = custom_rtc_ep.as_deref().unwrap_or_default();
        emit(UiEvent::Connecting("Negotiating WebRTC (/realtime/sd)…".to_string()));
        let mut res = if rust_custom {
            match native_signal.as_mut(){
                Some(signal)=>signal.exchange_offer_once(&cfg.prompt,&offer_sdp,&cfg.model,&cfg.reasoning,&stop_flag).await,
                None=>Err(SignalingError::Other("Native signaling attempt missing".into())),
            }
        } else {
            signaling::exchange_offer_custom_url(
            ep,
            custom_rtc_key.as_deref(),
            &cfg.prompt,
            &offer_sdp,
            &cfg.model,
            &cfg.reasoning,
            proxy_override.as_deref(),
        )
        .await
        };
        if rust_custom&&res.is_err()&&!stop_flag.load(Ordering::Acquire){
            if let Some(signal)=native_signal.as_mut(){
                if let Some(retry)=recover_unknown_native_admission(rtc.as_ref(),signal,&offer_sdp,&cfg,&stop_flag,&mut steer_rx,&emit).await{
                    match retry{
                        Ok((p,r,answer))=>{rtc=Arc::new(p);rtc_rx=r;res=Ok(answer);fresh_signaling_recovered=true;}
                        Err(e)=>{res=Err(e);}
                    }
                }
            }
        }
        match res
        {
            Ok(ans) => (ans, "webrtc-lora".to_string()),
            Err(e) => {
                let msg = e.message().to_string();
                logx::error("HTTP", &msg);
                emit(UiEvent::Error(msg.clone()));
                shared_state.set_live_status("Error", None, None);
                summary.error = Some(msg);
                return summary;
            }
        }
    } else if let Some(fb) = fallback_auth {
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

    if fresh_signaling_recovered&&(stop_flag.load(Ordering::Acquire)||!steer_rx.is_empty()){
        // The answer has not been applied, so no old task may start.
        emit(UiEvent::Finished("Cancelled or superseded".into()));
        shared_state.set_live_status("Idle",None,None);
        return summary;
    }
    if let Err(e) = rtc.set_answer_sdp(&answer.sdp) {
        logx::error("RTC", &e);
        emit(UiEvent::Error(e.clone()));
        shared_state.set_live_status("Error", Some(active_acct_label), None);
        summary.error = Some(e);
        return summary;
    }

    // Wait for WebRTC DataChannel session.created (up to 12s)
    let mut session_id = answer.session_id.clone();
    let mut session_created = false;
    let mut epoch_protocol=false;
    let mut terminal_protocol=false;
    let mut delivery_protocol=false;
    let mut delivery_ledger=BatchDeliveryLedger::default();
    let mut expected_protocol_ready=None::<Value>;
    let mut ready_ack_seen=false;
    let mut frame_authority=None;
    let mut roi_authority=None;
    let deadline_sc = Instant::now() + Duration::from_secs(12);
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
                            let native_caps=v["session"]["computer"]["capabilities"].as_array();
                            let legacy_caps=v["session"]["capabilities"].as_array();
                            let cap_has=|name:&str|native_caps.or(legacy_caps).is_some_and(|a|a.iter().any(|x|x.as_str()==Some(name)));
                            if is_custom_webrtc&&native_caps.is_some()&&legacy_caps.is_some()&&["opendive_request_turn_epoch_v1","opendive_exact_frame_v1","opendive_source_roi_v1",TERMINAL_CAP,DELIVERY_CAP].into_iter().any(|name|native_caps.unwrap().iter().any(|x|x.as_str()==Some(name))!=legacy_caps.unwrap().iter().any(|x|x.as_str()==Some(name))){let msg="Conflicting protocol capability declarations; no actions".to_owned();summary.error=Some(msg.clone());emit(UiEvent::Error(msg));return summary;}
                            epoch_protocol=is_custom_webrtc&&cap_has("opendive_request_turn_epoch_v1");
                            delivery_protocol=is_custom_webrtc&&cap_has(DELIVERY_CAP);
                            if delivery_protocol&&(!epoch_protocol||!cap_has("opendive_exact_frame_v1")||!rtc.is_rust()){let msg="Delivery capability requires verified exact-frame native epoch protocol".to_owned();summary.error=Some(msg.clone());emit(UiEvent::Error(msg));return summary;}
                             if is_custom_webrtc&&cap_has(TERMINAL_CAP)&&(!epoch_protocol||!cap_has("opendive_exact_frame_v1")){
                                 let msg="Terminal ACK capability requires exact-frame epoch protocol; no actions".to_owned();summary.error=Some(msg.clone());emit(UiEvent::Error(msg));return summary;
                             }
                            if epoch_protocol {
                                let actual=v["session"]["id"].as_str();
                                if actual.is_none()||actual!=answer.session_id.as_deref() {
                                    let msg="Verified session identity required for epoch protocol".to_owned();summary.error=Some(msg.clone());emit(UiEvent::Error(msg));return summary;
                                }
                                let mut ready=json!({"type":"computer.protocol.ready","session_id":actual.unwrap(),"capability":"opendive_request_turn_epoch_v1"});
                                if recorder.is_some() && cap_has("opendive_model_trace_v1"){ready["model_trace"]=json!(true);}
                                if delivery_protocol{ready["delivery_capability"]=json!(DELIVERY_CAP);}
                                let wants_exact=cap_has("opendive_exact_frame_v1");
                                if wants_exact {
                                    if !rtc.is_rust(){let msg="Exact RTP frame capability requires Rust RTC".to_owned();summary.error=Some(msg.clone());emit(UiEvent::Error(msg));return summary;}
                                    frame_authority=FrameAuthority::new(rtc.clone(),actual.unwrap().to_owned(),target_hwnd,cfg.width,cfg.height);
                                    if frame_authority.is_none(){let msg="Exact frame scope unavailable; no actions".to_owned();summary.error=Some(msg.clone());emit(UiEvent::Error(msg));return summary;}
                                    ready["frame_capability"]=json!("opendive_exact_frame_v1");
                                    terminal_protocol=cap_has(TERMINAL_CAP);
                                    if terminal_protocol{ready["terminal_capability"]=json!(TERMINAL_CAP);}
                                    if cap_has("opendive_source_roi_v1"){
                                        roi_authority=Some(RoiAuthority::new(rtc.clone(),frame_authority.as_ref().unwrap().clone(),actual.unwrap().to_owned()));
                                        ready["roi_capability"]=json!("opendive_source_roi_v1");
                                    }
                                }
                                if !rtc.send_json(&ready.to_string()) {
                                    if let Some(a)=&roi_authority{a.stop();}
                                    if let Some(a)=&frame_authority{a.stop();}
                                    let msg="Epoch protocol readiness delivery failed; no actions".to_owned();summary.error=Some(msg.clone());emit(UiEvent::Error(msg));return summary;
                                }
                                logx::info("PROTO",&format!("Protocol ready local send accepted: epoch=true frame={} roi={} terminal={}",ready["frame_capability"].is_string(),ready["roi_capability"].is_string(),ready["terminal_capability"].is_string()));
                                expected_protocol_ready=Some(ready);
                            }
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
    if let Some(ref sid) = session_id {
        if let Ok(mut vfs) = shared_state.vfs.lock() {
            vfs.record_session_start(sid, &cfg.prompt, &cfg.model, &active_acct_label);
        }
    }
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
        frame_authority.clone(),
        roi_authority.clone(),
    ) {
        Ok(v) => v,
        Err(e) => {
            if let Some(a)=&roi_authority{a.stop();}
            if let Some(a)=&frame_authority{a.stop();}
            logx::error("VIDEO", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status("Error", Some(active_acct_label), None);
            summary.error = Some(e);
            return summary;
        }
    };

    let mut mic = if cfg.audio_file.is_some() {
        None
    } else if cfg.enable_mic {
        Some(MicStreamer::start(
            rtc.clone(),
            mic_enabled.clone(),
            mic_level.clone(),
            recorder.clone(),
        ))
    } else {
        None
    };

    // Optional headless WAV injector over native WebRTC Opus RTP (`--audio-file <48kHz_mono.wav>`)
    if let Some(ref wav_path) = cfg.audio_file {
        let rtc_wav = rtc.clone();
        let stop_wav = stop_flag.clone();
        let path_owned = wav_path.clone();
        std::thread::spawn(move || {
            match std::fs::read(&path_owned) {
                Ok(bytes) if bytes.len() > 44 => {
                    // Wait 650ms for first H.264 IDR keyframe to arrive at server before speaking
                    std::thread::sleep(Duration::from_millis(650));
                    let pcm_bytes = &bytes[44..];
                    let mut samples = Vec::with_capacity(pcm_bytes.len() / 2);
                    for ch in pcm_bytes.chunks_exact(2) {
                        samples.push(i16::from_le_bytes([ch[0], ch[1]]));
                    }
                    // Append 1.1s of trailing silence so server Silero VAD fires `end` deterministically!
                    samples.extend(std::iter::repeat_n(0i16, 48_000 * 11 / 10));
                    logx::info(
                        "AUDIO",
                        &format!(
                            "Streaming --audio-file ({:.2}s @ 48kHz) over native WebRTC Opus RTP: {}",
                            (samples.len() as f64 / 48_000.0),
                            path_owned
                        ),
                    );
                    for frame960 in samples.chunks(960) {
                        if stop_wav.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut buf = [0i16; 960];
                        buf[..frame960.len()].copy_from_slice(frame960);
                        let _ = rtc_wav.push_audio_pcm16_48k_mono(&buf);
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                Ok(_) => logx::warn("AUDIO", &format!("WAV file too short: {}", path_owned)),
                Err(e) => logx::error("AUDIO", &format!("Failed reading --audio-file {}: {}", path_owned, e)),
            }
        });
    }

    // Dedicated executor worker thread with official Skydive `replace_queued` preemption queue!
    type QueuedItem = (u64, Vec<ReadyCommand>);
    type InnerQueue = (VecDeque<QueuedItem>, bool);
    type SharedCmdQueue = (Mutex<InnerQueue>, Condvar);
    let cmd_queue: Arc<SharedCmdQueue> =
        Arc::new((Mutex::new((VecDeque::new(), false)), Condvar::new()));
    let local_failure=Arc::new(Mutex::new(None::<(u64,&'static str)>));
    let failure_worker=local_failure.clone();
    let last_delivery=Arc::new(Mutex::new(None::<(u64,&'static str)>));
    let delivery_worker=last_delivery.clone();
    let replace_epoch = Arc::new(AtomicU64::new(0));
    let command_commit_gate=Arc::new(Mutex::new(()));
    let server_cancel_through=Arc::new(AtomicU64::new(0));
    let (review_tx,mut review_rx)=tokio::sync::mpsc::unbounded_channel::<(u64,u64,Instant,Option<crate::input::pointer_guard::WindowStamp>,bool)>();
    let mut review_open=false;
    let mut typed_generation=0u64;
    let mut highest_server_turn=0u64;
    let mut terminal_events:VecDeque<String>=VecDeque::new();
    let mut pending_safety_acks:VecDeque<(Arc<AtomicBool>,Value,Instant)>=VecDeque::new();

    let exec_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let exec_finished = Arc::new(AtomicBool::new(false));
    let exec_count_w = exec_count.clone();
    let exec_fin_w = exec_finished.clone();
    let finish_gate=Arc::new(Mutex::new(FinishGate::default()));
    let finish_gate_w=finish_gate.clone();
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
    let queue_w = cmd_queue.clone();
    let epoch_w = replace_epoch.clone();
    let commit_gate_w=command_commit_gate.clone();
    let server_cancel_w=server_cancel_through.clone();
    let (fw, fh) = (cfg.width, cfg.height);

    let interactive_mode = cfg.interactive;
    let video_fence_exec = video.fence.clone();
    let authority_exec=frame_authority.clone();
    let exec_thread = std::thread::spawn(move || {
        let fence_ctx = video_fence_exec.clone();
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
        executor.frame_fence = Some(video_fence_exec);
        executor.replace_epoch=Some(epoch_w.clone());
        executor.commit_gate=commit_gate_w;executor.server_cancel_through=Some(server_cancel_w.clone());
        executor.custom_safety=is_custom_webrtc;
        executor.frame_authority=authority_exec;
        executor.shared_state = Some(shared_w.clone());
        executor.interactive_mode = interactive_mode;
        let mut seen_epoch=0u64;let mut seen_turn=0u64;let mut release_uncertain=false;
        loop {
            // Even with no newly queued commands, a blocked/cancelled old held input must be released.
            if executor.is_interrupted() {release_uncertain=!executor.release_all();executor.reset_action_baseline_flag();}
            let item={
                let(lock,cvar)=&*queue_w;let mut guard=lock.lock().unwrap();
                if guard.0.is_empty()&&!guard.1&&!stop_w.load(Ordering::Acquire){
                    guard=cvar.wait_timeout(guard,Duration::from_millis(25)).unwrap().0;
                }
                if guard.1||stop_w.load(Ordering::Acquire){break}
                guard.0.pop_front()
            };
            let Some((batch_epoch,batch))=item else{continue};
            let turn=batch.first().and_then(|rc|rc.turn_epoch).unwrap_or(0);
            if batch_epoch!=seen_epoch||turn!=seen_turn||release_uncertain{
                release_uncertain=!executor.release_all();
                executor.clear_takeover_tracking();executor.reset_action_baseline_flag();
                seen_epoch=batch_epoch;seen_turn=turn;
            }
            executor.active_epoch=batch_epoch;executor.active_server_turn=turn;
            executor.rtt_credit_ms = batch
                .first()
                .and_then(|rc| rc.input_video_capture_ntp_ms)
                .map(|cap_ntp| (now_ntp_ms() - cap_ntp).clamp(0, 1500) as u64)
                .unwrap_or(0);

            let batch_single=batch.len()==1;
            let mut result_finish:Option<FinishKey>=None;
            let mut legacy_finish:Option<bool>=None;
            let mut results = Vec::with_capacity(batch.len());
            let mut batch_aborted=release_uncertain||executor.is_interrupted()||
                (epoch_protocol&&(turn==0||batch.iter().any(|c|c.turn_epoch!=Some(turn))));
            if batch_aborted {
                executor.release_all();
            } else if !executor.has_pending_action_baseline
                && batch.iter().any(|rc| {
                    let rt = rc
                        .command
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let ct = rt.strip_prefix("computer.").unwrap_or(rt);
                    matches!(
                        ct,
                        "move"
                            | "click"
                            | "double_click"
                            | "right_click"
                            | "middle_click"
                            | "drag"
                            | "scroll"
                            | "hold"
                            | "release"
                            | "press"
                            | "key"
                            | "hotkey"
                            | "keys"
                            | "text"
                            | "type"
                            | "focus"
                            | "activate"
                            | "maximize"
                            | "minimize"
                            | "restore"
                    )
                })
            {
                fence_ctx.snapshot_action_baseline(Some((executor.cur_x, executor.cur_y)));
                executor.has_pending_action_baseline = true;
            }
            for rc in batch {
                if !batch_aborted&&executor.is_interrupted(){
                    executor.release_all();
                    batch_aborted = true;
                }
                if batch_aborted {
                    logx::info(
                        "CMD",
                        &format!(
                            "batch={} id={} -> skipped (replaced/interrupted)",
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
                        turn_epoch:rc.turn_epoch,command_id:rc.command_id,status:"skipped",timestamp:None,
                        code:Some(if release_uncertain{"commit_uncertain"}else{"cancelled_before_commit"}),
                        output:if is_custom_webrtc{Some(json!({"not_executed":true}))}else{None},
                    });
                    continue;
                }
                let cursor_before = [executor.cur_x, executor.cur_y];
                let raw_kind=rc.command["type"].as_str().unwrap_or("");
                let terminal_kind=raw_kind.trim_start_matches("computer.");
                let is_finish=matches!(terminal_kind,"stop"|"hangup"|"task.finish"|"done");
                let exact_terminal=terminal_protocol&&raw_kind=="computer.task.finish";
                let exec_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if is_finish&&executor.frame_authority.is_some()&&!exact_terminal{
                        ExecOutcome::failed("Exact-frame task completion requires negotiated terminal protocol".into(),"terminal_capability_unavailable")
                    }else if exact_terminal{
                        let exact_ref=rc.observation_ref.as_ref().filter(|r|
                            r["capture_ntp_ms"].as_i64()==rc.input_video_capture_ntp_ms&&rc.input_video_capture_ntp_ms.is_some());
                        if !batch_single||turn==0{
                            ExecOutcome::failed("Terminal command must be a singleton current-turn receipt".into(),"terminal_batch_invalid")
                        }else if !exact_ref.is_some_and(|r|executor.frame_authority.as_ref().is_some_and(|a|a.terminal_ref_valid(r))){
                            ExecOutcome::failed("Terminal reference or current scope unverified".into(),"terminal_ref_unavailable")
                        }else if executor.check_human_mouse_takeover().is_some(){
                            ExecOutcome{status:"interrupted",summary:"terminal superseded by user takeover".into(),finish:false,ui_note:None,code:Some("user_takeover"),output:Some(json!({"not_executed":true}))}
                        }else{
                            executor.execute_bound(&rc.command,exact_ref)
                        }
                    }else{
                        executor.execute_bound(&rc.command,rc.observation_ref.as_ref())
                    }
                }));
                let mut outcome = match exec_res {
                    Ok(o) => o,
                    Err(p) => {
                        let msg = p.downcast_ref::<&str>().copied().or_else(|| p.downcast_ref::<String>().map(|s| s.as_str())).unwrap_or("unknown panic");
                        logx::error("CMD", &format!("exec_thread PANIC in batch={} type={}: {}", rc.batch_seq, raw_kind, msg));
                        ExecOutcome::failed(format!("internal panic: {}", msg), "execution_failed")
                    }
                };
                if outcome.status=="succeeded"&&executor.is_interrupted(){
                    // A raced commit may have had an effect; never attest finish or repeat the old action.
                    let t=rc.command["type"].as_str().unwrap_or("").trim_start_matches("computer.");
                    let may_have_effect=matches!(t,"click"|"double_click"|"right_click"|"middle_click"|"scroll"|"drag"|"hold"|"press"|"key"|"hotkey"|"keys"|"text"|"type"|"focus"|"activate"|"maximize"|"minimize"|"restore");
                    outcome.status="interrupted";outcome.finish=false;outcome.code=Some(if may_have_effect{"commit_uncertain"}else{"cancelled_before_commit"});
                    outcome.output=Some(json!({"reason":"turn_cancelled_after_execution_boundary","not_executed":false,"uncertain_effect":may_have_effect,"actual_frame":[executor.cur_x,executor.cur_y]}));
                }
                if exact_terminal&&outcome.finish&&outcome.status=="succeeded"&&!executor.is_interrupted(){
                    let key=FinishKey{epoch:turn,queue_epoch:batch_epoch,id:rc.command_id.clone(),reference:rc.observation_ref.clone().unwrap()};
                    let registered=finish_gate_w.lock().ok().is_some_and(|mut g|g.begin(key.clone(),Instant::now()));
                    if registered{
                        outcome.output=Some(json!({"finish_state":"accepted","observation_ref":key.reference}));
                        result_finish=Some(key);
                    }else{
                        outcome=ExecOutcome::failed("Terminal receipt already pending or superseded".into(),"terminal_already_pending");
                    }
                }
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
                if turn>0 {
                    if terminal_kind!="inspect" {
                        if let Ok(mut slot)=delivery_worker.lock(){
                            *slot=outcome.output.as_ref().and_then(|o|{
                                if outcome.status!="succeeded" || o["commit_state"]!="committed"{return None}
                                let m=if o["submitted"]==true{"搜索词已核对并按下回车，结果页尚未确认。"}
                                    else if o["field_value_verified"]==true{"已核对输入内容，后续结果尚未确认。"}
                                    else{match terminal_kind{
                                        "click"=>"已点击，页面变化尚未确认。",
                                        "text"|"type"=>"已发送文字，输入结果尚未确认。",
                                        "scroll"=>"已滚动，页面变化尚未确认。",
                                        _=>return None
                                    }};
                                Some((turn,m))
                            });
                        }
                    }
                    if let Ok(mut slot)=failure_worker.lock(){
                        *slot=match (outcome.code,outcome.output.as_ref()){
                            (Some("commit_uncertain"),Some(o))=>match o["reason"].as_str(){
                                Some("search_focus_unverified")=>Some((turn,"已点击，未找到可编辑的搜索框，未输入文字。")),
                                Some("search_write_rejected")=>Some((turn,"搜索框未接受写入，未按回车。")),
                                Some("search_focus_changed"|"search_value_unverified")=>Some((turn,"未能核对搜索框内容，未按回车。")),
                                Some("search_submission_unverified")=>Some((turn,"搜索词已核对，未能确认是否提交。")),
                                _=>None
                            },
                            (Some(code),Some(o)) if o["not_executed"]==true && o["commit_uncertain"]==false=>{
                                match code {
                                    "search_focus_unverified"=>Some((turn,"未确认搜索框焦点，未输入文字。")),
                                    "window_visual_required"|"visual_caption_unverified"=>Some((turn,"没能确认窗口按钮，这一步未执行。")),
                                    "observation_target_changed_or_unavailable"=>Some((turn,"目标窗口或画面已变化，这一步未执行。请让目标窗口可见后再试。")),
                                    "application_target_ambiguous"|"observation_target_ambiguous"=>Some((turn,"无法唯一确定目标窗口，这一步未执行。请先切到目标窗口。")),
                                    _=>None
                                }
                            },
                            _=>None
                        };
                    }
                }
                if let Some(ref rec) = rec_exec {
                    rec.record_event(
                        "cmd.exec",
                        json!({
                            "batch_seq":rc.batch_seq,"turn_epoch":rc.turn_epoch,
                            "command_id":rc.command_id,"command":rc.command,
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
                if outcome.finish{
                    // Outcome alone is not completion. Publish "Done" only after actual transport
                    // and (when negotiated) server confirmation. Original nonterminal UI unchanged.
                }else if let Some(note) = outcome.ui_note.clone() {
                    if let Ok(mut g) = last_note_w.lock() {
                        *g = if note.is_empty() {
                            None
                        } else {
                            Some(note.clone())
                        };
                    }
                    shared_w.update_live_metrics(None, Some(note.clone()));
                    let _ = ui_tx_w.send(UiEvent::AiMessage(note));
                } else if !outcome.summary.ends_with("()") {
                    shared_w.update_live_metrics(None, Some(outcome.summary.clone()));
                    let _ = ui_tx_w.send(UiEvent::ActionUpdate(outcome.summary.clone()));
                }
                if outcome.code == Some("user_takeover") {
                    let mut ev=json!({"type":"computer.user_takeover","command_id":rc.command_id,"reason":"human_mouse_moved","timestamp":now_ntp_ms()});
                    if let Some(e)=rc.turn_epoch{ev["turn_epoch"]=json!(e);}
                    let takeover_ev=ev.to_string();
                    let _ = rtc_w.send_json(&takeover_ev);
                } else if is_custom_webrtc && outcome.status == "failed" && outcome.code!=Some("window_visual_required") {
                    let nack=build_input_nack_for_turn(&rc.command_id,outcome.code.unwrap_or("execution_failed"),&outcome.summary,rc.turn_epoch);
                    let _ = rtc_w.send_json(&nack);
                }
                let failed_or_interrupted =
                    outcome.status == "failed" || outcome.status == "interrupted";
                if !rc.command_id.starts_with("spec_") {
                    let wire_output = if !is_custom_webrtc {
                        if terminal_kind == "inspect" {
                            None
                        } else {
                            outcome.output.and_then(|mut o| {
                                if let Some(m) = o.as_object_mut() {
                                    for k in [
                                        "commit_state",
                                        "actual_frame",
                                        "commit_uncertain",
                                        "motion_outcome",
                                        "not_executed",
                                        "reason",
                                        "requested_frame",
                                        "simulated",
                                        "uncertain_effect",
                                    ] {
                                        m.remove(k);
                                    }
                                    if m.is_empty() {
                                        return None;
                                    }
                                }
                                Some(o)
                            })
                        }
                    } else {
                        outcome.output
                    };
                    results.push(CommandResult {
                        turn_epoch:rc.turn_epoch,command_id:rc.command_id,
                        status: outcome.status,
                        timestamp: ts,
                        code: outcome.code,
                        output: wire_output,
                    });
                }
                if failed_or_interrupted {
                    release_uncertain=!executor.release_all();
                    batch_aborted=true;
                    continue;
                }
                if outcome.finish&&!executor.is_interrupted()&&!exact_terminal {
                    let raw_t=terminal_kind;
                    legacy_finish=Some(raw_t.ends_with("hangup")||raw_t.ends_with("stop"));
                }
            }
            if !results.is_empty() {
                if let Some(k)=&result_finish{
                    // A real superseding turn before delivery cannot send old success.
                    if executor.is_interrupted(){
                        if let Some(r)=results.iter_mut().find(|r|r.command_id==k.id&&r.turn_epoch==Some(k.epoch)){
                            r.status="interrupted";r.timestamp=None;r.code=Some("cancelled_before_commit");r.output=if is_custom_webrtc{Some(json!({"not_executed":true}))}else{None};
                        }
                    }
                }
                let ack = build_command_results_json(&results);
                let ok = rtc_w.send_json(&ack);
                if let Some(k)=&result_finish{
                    let accepted=results.iter().any(|r|r.command_id==k.id&&r.turn_epoch==Some(k.epoch)&&r.status=="succeeded");
                    if let Ok(mut g)=finish_gate_w.lock(){g.mark_sent(k,ok&&accepted&&!executor.is_interrupted());}
                }
                if let Some(hard)=legacy_finish{
                    if ok&&!batch_aborted&&!executor.is_interrupted(){
                        let _=ui_tx_w.send(UiEvent::AiMessage("Done".to_owned()));
                        if !interactive_mode||hard{exec_fin_w.store(true,Ordering::SeqCst);}
                        else{let _=ui_tx_w.send(UiEvent::ActionUpdate("✓ 完成，等待下一条语音/文字指令".to_owned()));}
                    }else{let _=ui_tx_w.send(UiEvent::ActionUpdate("任务结束回执未送达或已取消，未确认完成".to_owned()));}
                }
                if let Some(ref rec) = rec_exec {
                    if let Ok(v) = serde_json::from_str::<Value>(&ack) {
                        rec.record_event("rtc.send", json!({ "ok": ok, "payload": v }));
                    }
                    let mut post_ctx = snapshot_desktop_context(src_ox, src_oy, src_w, src_h);
                    rec.record_event("win.context", post_ctx.clone());
                    if is_custom_webrtc {
                        let rel_ms = fence_ctx.latest_push_rel_ms();
                        let seq = fence_ctx.latest_push_seq();
                        if let Some(m) = post_ctx.as_object_mut() {
                            m.insert("latest_push_rel_ms".to_string(), json!(rel_ms));
                            m.insert("latest_push_seq".to_string(), json!(seq));
                        }
                        let ctx_msg = json!({
                            "type": "computer.context",
                            "latest_push_rel_ms": rel_ms,
                            "latest_push_seq": seq,
                            "context": post_ctx,
                        })
                        .to_string();
                        let _ = rtc_w.send_json(&ctx_msg);
                    }
                } else if is_custom_webrtc {
                    let mut post_ctx = snapshot_desktop_context(src_ox, src_oy, src_w, src_h);
                    let rel_ms = fence_ctx.latest_push_rel_ms();
                    let seq = fence_ctx.latest_push_seq();
                    if let Some(m) = post_ctx.as_object_mut() {
                        m.insert("latest_push_rel_ms".to_string(), json!(rel_ms));
                        m.insert("latest_push_seq".to_string(), json!(seq));
                    }
                    let ctx_msg = json!({
                        "type": "computer.context",
                        "latest_push_rel_ms": rel_ms,
                        "latest_push_seq": seq,
                        "context": post_ctx,
                    })
                    .to_string();
                    let _ = rtc_w.send_json(&ctx_msg);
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
    let mut audio_observation_ticks=0u64;
    stats_tick.tick().await;
    let tab_cache=Arc::new(std::sync::Mutex::new(None::<(Instant,Value)>));
    let tab_busy=Arc::new(AtomicBool::new(false));
    let mut ctx_tick = tokio::time::interval(Duration::from_millis(450));
    let mut last_ctx_sig = String::new();
    let mut calibrated_push_ctx = false;
    let mut esc_tick=tokio::time::interval(Duration::from_millis(35));
    let mut notice_tick=tokio::time::interval(Duration::from_millis(40));
    let mut finish_tick=tokio::time::interval(Duration::from_millis(40));
    let mut prev_esc_down = false;
    let mut last_esc_tap: Option<Instant> = None;
    let deadline = cfg
        .timeout_secs
        .map(|s| Instant::now() + Duration::from_secs(s));

    while !stop_flag.load(Ordering::Relaxed)
        && !exec_finished.load(Ordering::Relaxed)
        && !rtc.shared().closed.load(Ordering::Relaxed)
    {
        if let Some(e)=video.failure(){
            // A failed MF encoder cannot be treated as a live frame or permit queued actions.
            summary.error=Some(e.clone());logx::error("VIDEO",&e);emit(UiEvent::Error(e));
            {if let Ok(_gate)=command_commit_gate.lock(){stop_flag.store(true,Ordering::SeqCst);replace_epoch.fetch_add(1,Ordering::AcqRel);}}
            let (lock,cvar)=&*cmd_queue;if let Ok(mut g)=lock.lock(){g.0.clear();g.1=true;}cvar.notify_all();break;
        }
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
            _=finish_tick.tick(),if terminal_protocol=>{
                // Only this event loop can publish negotiated completion. Prioritize queued human
                // steering and ordered server messages over a ready-but-not-yet-published receipt.
                let current_replace=replace_epoch.load(Ordering::Acquire);
                let permitted=!stop_flag.load(Ordering::Acquire)&&steer_rx.is_empty()&&rtc_rx.is_empty();
                let resolution=finish_gate.lock().ok().and_then(|mut g|g.resolve(Instant::now(),highest_server_turn,current_replace,server_cancel_through.load(Ordering::Acquire),stop_flag.load(Ordering::Acquire),permitted));
                if let Some(resolution)=resolution{
                    match resolution{
                        FinishResolution::Completed(k)=>{
                            let still_current=!stop_flag.load(Ordering::Acquire)&&steer_rx.is_empty()&&rtc_rx.is_empty()
                               &&highest_server_turn==k.epoch&&replace_epoch.load(Ordering::Acquire)==k.queue_epoch
                               &&server_cancel_through.load(Ordering::Acquire)<k.epoch
                               &&frame_authority.as_ref().is_some_and(|a|a.terminal_ref_valid(&k.reference));
                            if still_current{
                                // Freeze this exact completed epoch, never a later independent request.
                                if let Ok(_g)=command_commit_gate.lock(){server_cancel_through.fetch_max(k.epoch,Ordering::AcqRel);}
                                accumulator.block_through(k.epoch);cmd_queue.1.notify_all();
                                logx::info("PROTO","Terminal result delivered and exact server confirmation accepted");
                                emit(UiEvent::AiMessage("Done".into()));
                                if cfg.interactive{emit(UiEvent::ActionUpdate("✓ 完成，等待下一条语音/文字指令".into()));}
                                else{exec_finished.store(true,Ordering::Release);}
                            }else{
                                if let Ok(_g)=command_commit_gate.lock(){server_cancel_through.fetch_max(k.epoch,Ordering::AcqRel);}
                                accumulator.block_through(k.epoch);cmd_queue.1.notify_all();
                                logx::warn("PROTO","Terminal confirmation invalidated by changed scope or superseding input");
                                emit(UiEvent::ActionUpdate("任务终态已失效，未确认完成".into()));
                            }
                        }
                        FinishResolution::Unconfirmed(k)=>{
                            if let Ok(_g)=command_commit_gate.lock(){server_cancel_through.fetch_max(k.epoch,Ordering::AcqRel);}
                            accumulator.block_through(k.epoch);cmd_queue.1.notify_all();
                            logx::warn("PROTO","Terminal result or server confirmation unavailable; no completion");
                            emit(UiEvent::ActionUpdate("任务结束回执未确认，当前任务未完成".into()));
                        }
                        FinishResolution::Superseded(_)=>{logx::info("PROTO","Terminal receipt superseded; no completion");}
                    }
                }
            }
            _=notice_tick.tick(),if !pending_safety_acks.is_empty()=>{
                let n=pending_safety_acks.len();
                for _ in 0..n{
                    if let Some((seen,ack,until))=pending_safety_acks.pop_front(){
                        if seen.load(Ordering::Acquire){
                            let ok=rtc.send_json(&ack.to_string());
                            logx::info("SAFETY",&format!("blocked notice receipt sent={}",ok));
                        }else if Instant::now()<until{pending_safety_acks.push_back((seen,ack,until));}
                    }
                }
            }
            _ = esc_tick.tick() => {
                // Official Skydive emergency stop: double-tap Esc within 420ms stops session immediately.
                let down = win32::is_escape_pressed();
                if down && !prev_esc_down {
                    let now = Instant::now();
                    if let Some(prev) = last_esc_tap {
                        if now.duration_since(prev) <= Duration::from_millis(420) {
                            logx::info("UI", "Double-tap Esc detected -> stopping session immediately");
                            if let Ok(_gate)=command_commit_gate.lock(){stop_flag.store(true,Ordering::SeqCst);replace_epoch.fetch_add(1,Ordering::AcqRel);}
                            let (lock, cvar) = &*cmd_queue;
                            if let Ok(mut g) = lock.lock() {
                                g.0.clear();
                                g.1 = true;
                            }
                            cvar.notify_all();
                            break;
                        }
                    }
                    last_esc_tap = Some(now);
                }
                prev_esc_down = down;
            }
            _ = ctx_tick.tick() => {
                let mut ctx_val = snapshot_desktop_context(src_ox, src_oy, src_w, src_h);
                // Compare window state ignoring sub-pixel cursor jitter so we only log/send on real window/title/state change!
                // UIA is read-only here. A slow provider must never delay input or media.
                if target_hwnd.is_none() && matches!(ctx_val["fg_app"].as_str(),Some("chrome"|"edge")){
                    if let Ok(g)=tab_cache.lock(){
                        if let Some((ts,tabs))=g.as_ref(){
                            if ts.elapsed().as_millis()<1300 && tabs["title"]==ctx_val["fg_title"]{ctx_val["visible_tabs"]=tabs["items"].clone();}
                        }
                    }
                    if !tab_busy.swap(true,Ordering::AcqRel){
                        let cache=tab_cache.clone();let busy=tab_busy.clone();
                        tokio::task::spawn_blocking(move||{
                            let t=Instant::now();
                            let result=crate::input::search_field::visible_tabs(src_ox,src_oy,src_w,src_h);
                            if let Ok(mut slot)=cache.lock(){*slot=result.map(|v|(t,v));}
                            busy.store(false,Ordering::Release);
                        });
                    }
                }
                let mut sig_obj = ctx_val.clone();
                if let Some(m) = sig_obj.as_object_mut() {
                    m.remove("cursor_norm");
                }
                let sig = sig_obj.to_string();
                let push_seq = video.fence.latest_push_seq();
                let push_rel_ms = video.fence.latest_push_rel_ms();
                let sig_changed = sig != last_ctx_sig;
                let need_pts0_sync = !calibrated_push_ctx && push_seq >= 1;
                if sig_changed || need_pts0_sync {
                    if sig_changed {
                        if !is_custom_webrtc{last_ctx_sig=sig.clone();}
                        if let Some(ref rec) = recorder {
                            rec.record_event("win.context", ctx_val.clone());
                        }
                    }
                    if push_seq>=1&&!is_custom_webrtc{calibrated_push_ctx=true;}
                    if is_custom_webrtc {
                        if let Some(m) = ctx_val.as_object_mut() {
                            m.insert("latest_push_rel_ms".to_string(), json!(push_rel_ms));
                            m.insert("latest_push_seq".to_string(), json!(push_seq));
                        }
                        let ctx_msg = json!({
                            "type": "computer.context",
                            "latest_push_rel_ms": push_rel_ms,
                            "latest_push_seq": push_seq,
                            "context": ctx_val,
                        })
                        .to_string();
                        if rtc.send_json(&ctx_msg){last_ctx_sig=sig;if push_seq>=1{calibrated_push_ctx=true;}}
                    }
                }
            }
            _ = stats_tick.tick() => {
                rtc.request_stats();
                let st = rtc.stats();
                if audio_observation_ticks%3==0{
                    log_audio_observation(rtc.as_ref(),mic.as_ref().map(|m|m.observation_stats()),"live");
                    if let Some(t)=rtc.control_transport_stats(){logx::info("PROTO",&format!("Control delivery diagnostic {}",json!({"transport":t,"frame_metadata_coalesced":frame_authority.as_ref().map(|a|a.coalesced_count())})));}
                    if let Some(t)=rtc.video_transport_stats(){logx::info("VIDEO",&format!("Adaptive video delivery diagnostic {}",json!(t)));}
                }
                audio_observation_ticks=audio_observation_ticks.saturating_add(1);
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
            Some((turn,generation,start,browser,yes))=review_rx.recv()=>{
                review_open=false;
                let accepted=yes&&review_current(turn,highest_server_turn,generation,typed_generation,start.elapsed(),steer_rx.is_empty()&&rtc_rx.is_empty()&&!stop_flag.load(Ordering::Acquire))
                  &&browser.is_some()&&browser==crate::input::executor::current_browser();
                let mut sent=false;
                if accepted{
                    let msg=json!({"type":"input.text.append","source":"typed","event_id":format!("evt_{}",Uuid::new_v4().simple()),"text":REVIEW_REPLACEMENT});
                    sent=rtc.send_json(&msg.to_string());
                }
                logx::info("REVIEW",&format!("epoch={} accepted={} new_request_sent={}",turn,accepted,sent));
                if let Some(rec)=&recorder{rec.record_event("review.response",json!({"turn_epoch":turn,"accepted":accepted,"sent":sent,"old_action_replayed":false}));}
                if turn==highest_server_turn && generation==typed_generation {
                    emit(UiEvent::AiMessage(if sent{"已请求选中搜索词，请等待选中后输入新词。"}else if yes{"窗口或任务已变化，未发送新请求。"}else{"原操作未执行，可继续说出新指令。"}.into()));
                }
            }
            steer_opt = steer_rx.recv() => {
                typed_generation=typed_generation.wrapping_add(1);
                if let Some(text) = steer_opt {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        if epoch_protocol&&highest_server_turn>0 {
                            if let Ok(_gate)=command_commit_gate.lock(){server_cancel_through.fetch_max(highest_server_turn,Ordering::AcqRel);}
                            if let Some(a)=&roi_authority{a.cancel_through(highest_server_turn);}
                            accumulator.block_through(highest_server_turn);
                            if let Ok(mut g)=finish_gate.lock(){g.supersede_through(highest_server_turn);}
                            cmd_queue.1.notify_all();
                        }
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
                                "computer.speech.progress"=>{
                                    if v["phase"]=="trace_started" || v["phase"]=="trace_error"{
                                        logx::info("TRACE",&format!("GPU model trace phase={} session={}",v["phase"],v["trace_id"]));
                                    }
                                    if v["phase"]=="probe_search" && epoch_protocol && target_hwnd.is_none(){
                                        if let Some(epoch)=v["turn_epoch"].as_u64(){
                                            let probe_rtc=rtc.clone();
                                            tokio::task::spawn_blocking(move||{
                                                let focused=crate::input::search_field::SearchField::focused().is_some();
                                                let probe=json!({"type":"computer.search.focus","turn_epoch":epoch,"focused":focused});
                                                logx::info("FIELD",&format!("epoch={epoch} web_search_focus={focused}"));
                                                let _=probe_rtc.send_json(&probe.to_string());
                                            });
                                        }
                                    }
                                }
                                "computer.protocol.ready.ack"=>{
                                    let exact=expected_protocol_ready.as_ref().is_some_and(|q|ready_ack_matches(q,&v));
                                    logx::info("PROTO",&format!("Protocol ready server confirmation matched={} duplicate={}",exact,ready_ack_seen));
                                    if exact{ready_ack_seen=true;}
                                    // Observation only: never authorizes or delays actions, audio or terminal processing.
                                }
                                "computer.roi.request" => {
                                    // Read-only optional observation, separate from the command/commit gate.
                                    if let Some(a)=&roi_authority{a.request(&v);}
                                }
                                "computer.commands" => {
                                    if epoch_protocol{
                                        let Some(turn)=v["turn_epoch"].as_u64().filter(|e|*e>0)else{
                                            logx::warn("PROTO","missing negotiated turn_epoch; commands rejected");continue;
                                        };
                                        if turn<=server_cancel_through.load(Ordering::Acquire)||turn<highest_server_turn{continue}
                                        if turn>highest_server_turn{
                                            if let Ok(_gate)=command_commit_gate.lock(){server_cancel_through.fetch_max(turn-1,Ordering::AcqRel);}
                                            if let Some(a)=&roi_authority{a.cancel_through(turn-1);a.set_turn(turn);}
                                            accumulator.block_through(turn-1);
                                            if let Ok(mut g)=finish_gate.lock(){g.supersede_through(turn-1);}
                                            highest_server_turn=turn;cmd_queue.1.notify_all();
                                        }
                                    }
                                    let delivery=if delivery_protocol{
                                        match delivery_ledger.reserve(&v,highest_server_turn){
                                            Ok(x)=>x,
                                            Err(code)=>{
                                               logx::warn("PROTO",&format!("Batch delivery rejected: {}",code));
                                               // A malformed authoritative replacement cannot leave earlier
                                               // uncommitted work active. Exact duplicate deliveries do not
                                               // undo an already accepted transaction or get another receipt.
                                               if code!="duplicate_batch_or_command"&&v["replace_queued"]==true&&highest_server_turn>0{
                                                   if let Ok(_gate)=command_commit_gate.lock(){server_cancel_through.fetch_max(highest_server_turn,Ordering::AcqRel);}
                                                   accumulator.block_through(highest_server_turn);
                                                   if let Some(a)=&roi_authority{a.cancel_through(highest_server_turn);}
                                                   if let Ok(mut g)=finish_gate.lock(){g.supersede_through(highest_server_turn);}
                                                   cmd_queue.1.notify_all();
                                               }
                                               continue
                                            }
                                        }
                                    }else{None};
                                    let ingested=accumulator.ingest_batch_protocol(&v,epoch_protocol);
                                    if let Some(k)=delivery{
                                        let receive=k.matches_ingested(&ingested);
                                        let receipt=k.receipt(session_id.as_deref().unwrap_or(""),receive,rtc.stats().rtt_ms);
                                        let accepted=rtc.send_json(&receipt.to_string());
                                        logx::info("PROTO",&format!("Batch receipt local admission={} valid={} count={}",accepted,receive,k.ids.len()));
                                        if !accepted||!receive{
                                            // Never execute a batch after failed or unknown ACK admission.
                                            // Retire this epoch but permit a genuinely newer user turn.
                                            if let Ok(_gate)=command_commit_gate.lock(){server_cancel_through.fetch_max(k.epoch,Ordering::AcqRel);}
                                            accumulator.block_through(k.epoch);
                                            if let Some(a)=&roi_authority{a.cancel_through(k.epoch);}
                                            if let Ok(mut g)=finish_gate.lock(){g.supersede_through(k.epoch);}
                                            cmd_queue.1.notify_all();continue
                                        }
                                    }
                                    if ingested.replace_queued{if let Some(a)=&roi_authority{a.cancel_current_request();}}
                                    // Stream live `begin` / `delta` ink captions & speculative `begin` cursor pre-glide!
                                    let mut spec_moves: Vec<ReadyCommand> = Vec::new();
                                    for pv in &ingested.previews {
                                        let pt = pv
                                            .command
                                            .get("type")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("");
                                        if pt == "ink" || pt == "computer.ink" {
                                            if interactive_mode {
                                                let _ = crate::ui::overlay::overlay().apply_command(
                                                    &pv.command,
                                                    Some(&pv.command_id),
                                                    cfg.width,
                                                    cfg.height,
                                                    src_ox,
                                                    src_oy,
                                                    src_w,
                                                    src_h,
                                                );
                                            }
                                            if pv.command.get("tool").and_then(|x| x.as_str())
                                                == Some("eraser")
                                            {
                                                emit(UiEvent::AiMessage(String::new()));
                                            } else if let Some(t) = pv
                                                .command
                                                .get("text")
                                                .and_then(|x| x.as_str())
                                                .filter(|s| !s.trim().is_empty())
                                            {
                                                emit(UiEvent::AiMessage(t.trim().to_string()));
                                            }
                                        } else if !epoch_protocol&&pv.op=="begin"
                                            && (pt == "move" || pt == "computer.move")
                                            && pv.command.get("x").is_some()
                                            && pv.command.get("y").is_some()
                                        {
                                            spec_moves.push(ReadyCommand {
                                                batch_seq:pv.batch_seq,turn_epoch:None,
                                                command_id:format!("spec_{}",pv.command_id),
                                                input_video_capture_ntp_ms: None,
                                                observation_ref:None,
                                                command: pv.command.clone(),
                                            });
                                        }
                                    }
                                    if !spec_moves.is_empty() && ingested.commands.is_empty() {
                                        let (lock, cvar) = &*cmd_queue;
                                        if let Ok(mut g) = lock.lock() {
                                            if g.0.is_empty() {
                                                let ep = replace_epoch.load(Ordering::Acquire);
                                                g.0.push_back((ep, spec_moves));
                                                cvar.notify_all();
                                            }
                                        }
                                    }
                                    if ingested.replace_queued || !ingested.commands.is_empty() {
                                        let mut skipped_results = Vec::new();
                                        let (lock, cvar) = &*cmd_queue;
                                        if let Ok(mut g) = lock.lock() {
                                            let ep = if ingested.replace_queued {
                                                // Preserve HUD `ink` captions while ACKing preempted actions as `skipped`!
                                                while let Some((_, old_batch)) = g.0.pop_front() {
                                                    for old_rc in old_batch {
                                                        if old_rc.command_id.starts_with("spec_") {
                                                            continue;
                                                        }
                                                        let otype = old_rc
                                                            .command
                                                            .get("type")
                                                            .and_then(|x| x.as_str())
                                                            .unwrap_or("");
                                                        if !epoch_protocol&&(otype=="ink"||otype=="computer.ink"){
                                                            if let Some(txt_note) = old_rc
                                                                .command
                                                                .get("text")
                                                                .and_then(|x| x.as_str())
                                                                .filter(|s| !s.trim().is_empty())
                                                            {
                                                                emit(UiEvent::AiMessage(
                                                                    txt_note.trim().to_string(),
                                                                ));
                                                            }
                                                            skipped_results.push(CommandResult {
                                                                turn_epoch:old_rc.turn_epoch,command_id:old_rc.command_id,
                                                                status: "succeeded",
                                                                timestamp: Some(now_ntp_ms()),
                                                                code: None,
                                                                output: None,
                                                            });
                                                        } else {
                                                            skipped_results.push(CommandResult {
                                                                turn_epoch:old_rc.turn_epoch,command_id:old_rc.command_id,
                                                                status: "skipped",
                                                                timestamp: None,
                                                                code: None,
                                                                output: None,
                                                            });
                                                        }
                                                    }
                                                }
                                                let _gate=command_commit_gate.lock().expect("commit gate");
                                                replace_epoch.fetch_add(1,Ordering::AcqRel)+1
                                            } else {
                                                replace_epoch.load(Ordering::Acquire)
                                            };
                                            if !ingested.commands.is_empty() {
                                                g.0.push_back((ep, ingested.commands));
                                            }
                                        }
                                        cvar.notify_all();
                                        if !skipped_results.is_empty() {
                                            let ack = build_command_results_json(&skipped_results);
                                            let _ = rtc.send_json(&ack);
                                        }
                                    }
                                }
                                "computer.task.finished"=>{
                                    if terminal_protocol{
                                        // Ordered real server confirmation may arrive before local SCTP send returns.
                                        let accepted=finish_gate.lock().ok().is_some_and(|mut g|g.confirm(&v,session_id.as_deref().unwrap_or("")));
                                        logx::info("PROTO",&format!("Terminal server confirmation matched={accepted}"));
                                    }
                                }
                                "computer.label.updated" => {
                                    let lbl = v
                                        .get("label")
                                        .or_else(|| v.get("title"))
                                        .or_else(|| v.get("text"))
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .trim()
                                        .to_string();
                                    if !lbl.is_empty() {
                                        if let Ok(mut vfs) = shared_state.vfs.lock() {
                                            vfs.set_working_title(Some(lbl.clone()));
                                        }
                                        emit(UiEvent::TaskLabel(lbl));
                                    }
                                }
                                "tool.call" | "computer.tool.call" => {
                                    let call_id = v
                                        .get("call_id")
                                        .or_else(|| v.get("id"))
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let name = v
                                        .get("name")
                                        .or_else(|| v.get("tool"))
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("");
                                    let args = v.get("arguments").or_else(|| v.get("input")).unwrap_or(&v);
                                    let res = shared_state.vfs.lock().unwrap().execute_tool_call(name, args);
                                    let reply = match res {
                                        Ok(output) => json!({
                                            "type": "tool.result.submit",
                                            "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
                                            "call_id": call_id,
                                            "name": name,
                                            "status": "succeeded",
                                            "output": output,
                                        }),
                                        Err(err) => json!({
                                            "type": "tool.result.submit",
                                            "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
                                            "call_id": call_id,
                                            "name": name,
                                            "status": "failed",
                                            "error": err,
                                        }),
                                    };
                                    let _ = rtc.send_json(&reply.to_string());
                                }
                                "computer.safety.started" => {
                                    emit(UiEvent::SafetyChecking(true));
                                }
                                "computer.safety.finished"|"computer.task.incomplete" => {
                                    if epoch_protocol{
                                        if let Some(notice)=parse_terminal_notice(&v){
                                            let turn=notice.epoch();let id=notice.event_id().to_owned();
                                            if terminal_events.contains(&id){continue}
                                            if terminal_events.len()>=128{terminal_events.pop_front();}
                                            terminal_events.push_back(id);
                                            let (kind,uncertain)=match &notice{crate::input::protocol::TerminalNotice::Safety{..}=>("safety",false),crate::input::protocol::TerminalNotice::Incomplete{uncertain_effect,..}=>("incomplete",*uncertain_effect)};
                                            logx::info("PROTO",&format!("Terminal notice kind={} reason={} epoch={} uncertain_effect={}",kind,notice.reason_code_safe(),turn,uncertain));
                                            let old_notice=turn<highest_server_turn;
                                            // End only this monotonic turn and all older work, never a newer legitimate turn.
                                            if let Ok(_gate)=command_commit_gate.lock(){server_cancel_through.fetch_max(turn,Ordering::AcqRel);}
                                            if let Some(a)=&roi_authority{a.cancel_through(turn);}
                                             highest_server_turn=highest_server_turn.max(turn);accumulator.block_through(turn);
                                             if let Ok(mut g)=finish_gate.lock(){g.supersede_through(turn);}
                                            let mut dropped=Vec::new();
                                            let(lock,cvar)=&*cmd_queue;
                                            if let Ok(mut g)=lock.lock(){
                                                let mut kept=VecDeque::new();
                                                while let Some((ep,b))=g.0.pop_front(){
                                                    let mut live=Vec::new();
                                                    for rc in b{
                                                        if rc.turn_epoch.is_some_and(|e|e>turn){live.push(rc)}
                                                        else if !rc.command_id.starts_with("spec_"){dropped.push(CommandResult{command_id:rc.command_id,turn_epoch:rc.turn_epoch,status:"skipped",timestamp:None,code:Some("cancelled_before_commit"),output:Some(json!({"not_executed":true}))});}
                                                    }
                                                    if !live.is_empty(){kept.push_back((ep,live));}
                                                }
                                                g.0=kept;
                                            }
                                            cvar.notify_all();
                                            if !dropped.is_empty(){let _=rtc.send_json(&build_command_results_json(&dropped));}
                                            let received=Arc::new(AtomicBool::new(false));
                                            if !old_notice&&interactive_mode&&kind=="safety"&&!review_open{
                                                let browser=if notice.reason_code_safe()=="consequential_intent"&&v["review_offer"]=="select_web_search_text_v1"&&hwnd_addr.is_none(){crate::input::executor::current_browser()}else{None};
                                                let prompt=if browser.is_some(){"原删除请求已拦截。是否改为让助手在当前浏览器中定位网页搜索框，选中已有搜索词，等你输入新词？不删除对象，也不自动提交。".to_owned()}else{format!("{}\n\n当前请求已经结束，没有可供批准的具体动作。请检查目标后发出新的指令。",notice.static_message())};
                                                let tx=review_tx.clone();let generation=typed_generation;let start=Instant::now();
                                                let shared_rev = shared_state.clone();
                                                let reason_str = notice.reason_code_safe().to_string();
                                                if let Some(rec)=&recorder{rec.record_event("review.open",json!({"turn_epoch":turn,"replacement_available":browser.is_some()}));}
                                                review_open=std::thread::Builder::new().name("native-review".into()).spawn(move||{
                                                    let now_u = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d|d.as_secs()).unwrap_or(0);
                                                    let rev = crate::core::safety::PendingReview {
                                                        id: crate::core::safety::make_review_id("safety"),
                                                        source: crate::core::safety::AuditSource::ServerSafety,
                                                        risk_level: crate::core::safety::RiskLevel::Critical,
                                                        title: "高危操作已被 Guardian 安全拦截".to_string(),
                                                        action_label: if browser.is_some() { "改为选中搜索词".to_string() } else { "安全拦截详情".to_string() },
                                                        detail: prompt,
                                                        command_preview: format!("computer.safety.finished(reason={})", reason_str),
                                                        target_frame_xy: None,
                                                        target_screen_xy: None,
                                                        countdown_ms: None,
                                                        require_explicit: true,
                                                        allow_label: "了解并关闭 (Tab)".to_string(),
                                                        deny_label: "关闭 (Esc)".to_string(),
                                                        alternative_label: if browser.is_some() { Some("改为选中搜索词".to_string()) } else { None },
                                                        created_unix: now_u,
                                                    };
                                                    let dec = shared_rev.reviews.request_blocking(rev, Duration::from_secs(45), || false);
                                                    let accepted = dec == crate::core::safety::AuditDecision::AlternativeAccepted
                                                        || (browser.is_some() && dec == crate::core::safety::AuditDecision::ApprovedOnce);
                                                    let _=tx.send((turn,generation,start,browser,accepted));
                                                }).is_ok();
                                            }
                                            let detail=local_failure.lock().ok().and_then(|slot|(*slot).filter(|(e,_)|*e==turn && kind=="incomplete"));
                                            let delivery=last_delivery.lock().ok().and_then(|slot|(*slot).filter(|(e,_)|*e==turn && kind=="incomplete" && notice.reason_code_safe()=="semantic_effect_unverified"));
                                            if !old_notice {
                                                if let Some((_,m))=delivery{
                                                    if let Some(rec)=&recorder{rec.record_event("terminal.display",json!({"turn_epoch":turn,"kind":"unverified_effect","message":m,"uncertain_effect":uncertain}));}
                                                    let _=ui_tx.send(UiEvent::AiMessage(m.to_owned()));
                                                    let _=ui_tx.send(UiEvent::ActionUpdate("可继续说下一条指令".to_owned()));
                                                    continue
                                                }
                                            }
                                            let message=if old_notice{"上一任务已停止，当前新任务不受影响。".into()}else if let Some((_,m))=detail{m.to_owned()}else{notice.static_message()};
                                            if let Some(rec)=&recorder{rec.record_event("terminal.display",json!({"turn_epoch":turn,"kind":kind,"message":message,"uncertain_effect":uncertain}));}
                                            if ui_tx.send(UiEvent::TerminalNotice{message,received:received.clone()}).is_ok(){
                                                if let Some(ack)=notice.notice_ack(){
                                                    if pending_safety_acks.len()<64{pending_safety_acks.push_back((received,ack,Instant::now()+Duration::from_secs(4)));}
                                                }
                                            }
                                        } else {
                                            // A legacy unstructured safety message must never be interpreted as approval.
                                            if v["outcome"].as_str().is_some_and(|s|s!="allowed"){
                                                logx::warn("PROTO","unstructured safety notice; no approval");
                                                emit(UiEvent::AiMessage("此安全通知未形成授权，当前不执行受阻操作。".into()));
                                            }
                                        }
                                    }else{
                                        let outcome=v.get("outcome").and_then(|x|x.as_str()).unwrap_or("allowed");
                                        if outcome=="allowed" {
                                            emit(UiEvent::SafetyChecking(false));
                                        } else {
                                            let expl=v.get("explanation").and_then(|x|x.as_str()).unwrap_or("高危操作已被安全审查拦截");
                                            logx::warn("RTC",&format!("Safety {}: {}",outcome,expl));
                                            emit(UiEvent::SafetyBlocked(expl.to_string()));
                                            let now_u = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d|d.as_secs()).unwrap_or(0);
                                            shared_state.reviews.record_audit_event(crate::core::safety::AuditLogEntry {
                                                id: crate::core::safety::make_review_id("guardian"),
                                                source: crate::core::safety::AuditSource::ServerSafety,
                                                risk_level: crate::core::safety::RiskLevel::Critical,
                                                title: format!("Guardian 安全审查：{}", outcome),
                                                detail: expl.to_string(),
                                                command_preview: format!("computer.safety.finished({})", outcome),
                                                decision: crate::core::safety::AuditDecision::Denied,
                                                decided_by: "guardian".to_string(),
                                                created_unix: now_u,
                                                decided_unix: now_u,
                                            });
                                        }
                                    }
                                }
                                "session.closed" => {
                                    let reason = v
                                        .get("reason")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("server_closed");
                                    logx::info("RTC", &format!("session.closed ({})", reason));
                                    break;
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

    {
        let (lock, cvar) = &*cmd_queue;
        if let Ok(mut g) = lock.lock() {
            g.1 = true;
        }
        cvar.notify_all();
    }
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
    let final_mic_observation=if let Some(mut m) = mic.take() {
        m.stop();Some(m.observation_stats())
    }else{None};
    log_audio_observation(rtc.as_ref(),final_mic_observation,"capture_stopped_snapshot");
    logx::info("PROTO",&format!("Protocol ready server confirmation seen={}",ready_ack_seen));
    if let Some(a)=&roi_authority{a.stop();}
    video.stop();
    if let Some(a)=&frame_authority{a.stop();}

    summary.elapsed_s = t_start.elapsed().as_secs_f64();
    summary.frames_pushed = video.frames_pushed.load(Ordering::Relaxed);
    summary.keyframes_pushed = video.keyframes_pushed.load(Ordering::Relaxed);
    summary.pli_requests = video.pli_requests.load(Ordering::Relaxed);
    summary.rtc_stats = final_stats;
    summary.commands_executed = exec_count.load(Ordering::Relaxed);
    if summary.error.is_none() { summary.error=video.failure(); }
    summary.finished = summary.error.is_none() && exec_finished.load(Ordering::Relaxed);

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

    if let Some(ref sid) = summary.session_id {
        let st = if summary.error.is_some() {
            "error"
        } else if summary.finished {
            "done"
        } else {
            "stopped"
        };
        if let Ok(mut vfs) = shared_state.vfs.lock() {
            vfs.record_session_end(sid, st, summary.commands_executed);
        }
    }

    if rust_custom && summary.error.is_some() {
        shared_state.set_live_status("Error", None, None);
    } else if summary.finished {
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

/// Lightweight anti-oscillation & spatial-loop guard for `custom_lora` desktop control.
/// Detects exact repeats (`A->A`), 2-cycle/3-cycle ping-pong (`A->B->A->B`),
/// jittered 1-or-2-spot spatial traps (e.g. `(978,45)->(992,74)->(984,45)->(984,82)`),
/// and consecutive no-op clicks where the captured screen did not change.
#[derive(Default)]
struct LoraLoopGuard {
    recent_dsl: Vec<String>,
    recent_points: Vec<Option<(i32, i32)>>,
    stagnant_clicks: u32,
}

impl LoraLoopGuard {
    fn reset(&mut self) {
        self.recent_dsl.clear();
        self.recent_points.clear();
        self.stagnant_clicks = 0;
    }

    fn is_passive_dsl(clean_dsl: &str) -> bool {
        let lower = clean_dsl.trim().to_ascii_lowercase();
        lower.starts_with("wait(")
            || lower.starts_with("done(")
            || lower.starts_with("ink(")
            || lower.starts_with("scroll(")
    }

    fn near_pt(a: (i32, i32), b: (i32, i32)) -> bool {
        (a.0 - b.0).abs() <= 28 && (a.1 - b.1).abs() <= 28
    }

    fn extract_primary_point(commands: &[Value]) -> Option<(i32, i32)> {
        let mut fallback = None;
        for cmd in commands {
            let raw = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let ctype = raw.strip_prefix("computer.").unwrap_or(raw);
            if let (Some(x), Some(y)) = (
                cmd.get("x").and_then(|v| v.as_i64()),
                cmd.get("y").and_then(|v| v.as_i64()),
            ) {
                if matches!(
                    ctype,
                    "click" | "double_click" | "right_click" | "middle_click"
                ) {
                    return Some((x as i32, y as i32));
                }
                if ctype == "move" && fallback.is_none() {
                    fallback = Some((x as i32, y as i32));
                }
            }
        }
        fallback
    }

    /// Observe visual delta between previous frame (pre-click) and current frame (post-click).
    fn note_screen_mad(&mut self, mad: f64, last_had_pointer_click: bool) -> Option<&'static str> {
        if !last_had_pointer_click {
            self.stagnant_clicks = 0;
            return None;
        }
        if mad < 1.2 {
            self.stagnant_clicks += 1;
            if self.stagnant_clicks >= 2 {
                return Some("连续点击后画面无变化，已自动暂停");
            }
        } else {
            self.stagnant_clicks = 0;
        }
        None
    }

    /// Check candidate action BEFORE executing it. Returns `Some(reason)` to abort execution.
    fn check_and_record(
        &mut self,
        clean_dsl: &str,
        primary_pt: Option<(i32, i32)>,
        last_mad: Option<f64>,
    ) -> Option<&'static str> {
        if Self::is_passive_dsl(clean_dsl) {
            self.recent_dsl.push(clean_dsl.to_string());
            self.recent_points.push(None);
            return None;
        }

        let n = self.recent_dsl.len();

        // 1. Exact consecutive repeat: immediate stop if screen didn't change, else allow at most 1 retry
        if n >= 1 && self.recent_dsl[n - 1] == clean_dsl {
            if last_mad.map(|m| m < 2.0).unwrap_or(false) {
                return Some("检测到重复点击且画面无变化，已自动暂停");
            }
            if n >= 2 && self.recent_dsl[n - 2] == clean_dsl {
                return Some("检测到连续 3 次相同动作，已自动暂停");
            }
        }

        // 2. Period-2 ping-pong loop: A -> B -> A -> B
        if n >= 3
            && self.recent_dsl[n - 2] == clean_dsl
            && self.recent_dsl[n - 3] == self.recent_dsl[n - 1]
        {
            return Some("检测到两点往返循环点击，已自动暂停");
        }

        // 3. Period-3 oscillation loop: A -> B -> C -> A -> B -> C
        if n >= 5
            && self.recent_dsl[n - 3] == clean_dsl
            && self.recent_dsl[n - 4] == self.recent_dsl[n - 1]
            && self.recent_dsl[n - 5] == self.recent_dsl[n - 2]
        {
            return Some("检测到三步循环动作，已自动暂停");
        }

        // 4. Spatial 1-or-2-cluster trap with coordinate jitter (4 consecutive pointer steps inside <=2 small boxes)
        if let Some(p4) = primary_pt {
            if n >= 3 {
                if let (Some(p1), Some(p2), Some(p3)) = (
                    self.recent_points[n - 3],
                    self.recent_points[n - 2],
                    self.recent_points[n - 1],
                ) {
                    let covered_by_two = [p1, p2, p3, p4]
                        .iter()
                        .all(|&p| Self::near_pt(p, p3) || Self::near_pt(p, p4));
                    if covered_by_two {
                        return Some("检测到固定区域反复点击，已自动暂停");
                    }
                }
            }
        }

        self.recent_dsl.push(clean_dsl.to_string());
        self.recent_points.push(primary_pt);
        if self.recent_dsl.len() > 16 {
            self.recent_dsl.remove(0);
            self.recent_points.remove(0);
        }
        None
    }
}

/// Fast sampled Mean Absolute Difference (0..255) between two BGR24 frames,
/// ignoring a 24px box around the pointer crosshair so cursor movement alone never fakes UI change.
fn frame_mad_bgr24(
    a: &[u8],
    b: &[u8],
    w: usize,
    h: usize,
    ignore_cursor: Option<(i32, i32)>,
) -> f64 {
    let stride = (w * 3).div_ceil(4) * 4;
    if a.len() < stride * h || b.len() < stride * h || w == 0 || h == 0 {
        return 255.0;
    }
    let mut acc: u64 = 0;
    let mut count: u64 = 0;
    let step = 16usize;
    let mut y = 8usize;
    while y < h {
        let mut x = 8usize;
        while x < w {
            if let Some((cx, cy)) = ignore_cursor {
                if (x as i32 - cx).abs() <= 24 && (y as i32 - cy).abs() <= 24 {
                    x += step;
                    continue;
                }
            }
            let off = y * stride + x * 3;
            acc += (a[off] as i32 - b[off] as i32).unsigned_abs() as u64;
            acc += (a[off + 1] as i32 - b[off + 1] as i32).unsigned_abs() as u64;
            acc += (a[off + 2] as i32 - b[off + 2] as i32).unsigned_abs() as u64;
            count += 3;
            x += step;
        }
        y += step;
    }
    if count == 0 {
        0.0
    } else {
        acc as f64 / count as f64
    }
}

fn current_screen_cursor() -> Option<(i32, i32)> {
    let mut pt = win32::POINT::default();
    if unsafe { win32::GetCursorPos(&mut pt) } != 0 {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

/// Self-hosted G4 Qwen3-Omni-30B-A3B LoRA closed-loop visual desktop control session.
/// Captures live 1280x720 desktop/window frames, queries `POST /v1/opendive/act`,
/// and executes returned `computer.*` commands serially via `CommandExecutor`.
/// Safety guarantees:
/// - Empty prompt enters Standby (NEVER fabricates a prompt or fires blind clicks).
/// - Detects exact repeats, 2/3-cycle ping-pong, jittered spatial loops, and stagnant clicks.
/// - Instant `Esc` emergency stop and human mouse takeover detection on full desktop.
async fn run_lora_session(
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

    let endpoint = cfg
        .lora_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string());
    let Some(endpoint) = endpoint else {
        let msg = "Custom LoRA backend selected, but LoRA endpoint URL is empty. Set it in Web panel or --lora-url.".to_string();
        logx::error("LORA", &msg);
        emit(UiEvent::Error(msg.clone()));
        shared_state.set_live_status("Error", None, None);
        summary.error = Some(msg);
        return summary;
    };

    let proxy_override = cfg
        .proxy_override
        .clone()
        .or_else(|| shared_state.store.lock().unwrap().settings().proxy_override);

    emit(UiEvent::Connecting("Connecting to G4 LoRA…".to_string()));
    shared_state.set_live_status("Connecting", Some("G4 LoRA".to_string()), None);

    let health = match lora::probe_lora_health(
        &endpoint,
        cfg.lora_api_key.as_deref(),
        proxy_override.as_deref(),
    )
    .await
    {
        Ok(h) => h,
        Err(e) => {
            logx::error("LORA", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status("Error", None, None);
            summary.error = Some(e);
            return summary;
        }
    };

    // Optional target window lookup (same PrintWindow + PostMessageW path as Skydive mode)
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
            &format!(
                "Attached HWND {:p} '{}' ({}x{}) [LoRA mode]",
                hwnd, title, ww, hh
            ),
        );
        (Some(hwnd as usize), 0, 0, ww, hh)
    } else {
        let geo = capture::primary_monitor_geometry();
        (None, geo.origin_x, geo.origin_y, geo.width, geo.height)
    };

    let (lora_w, lora_h) = if target_hwnd.is_some() {
        (src_w.clamp(320, 1920), src_h.clamp(240, 1080))
    } else {
        let scale = (1920.0 / src_w.max(1) as f64)
            .min(1080.0 / src_h.max(1) as f64)
            .min(1.0);
        (
            ((src_w as f64 * scale).round() as i32).max(320),
            ((src_h as f64 * scale).round() as i32).max(240),
        )
    };
    logx::info(
        "VIDEO",
        &format!(
            "LoRA native capture geometry: src={}x{} -> frame={}x{} (enables 2x Zoom-Inspect)",
            src_w, src_h, lora_w, lora_h
        ),
    );

    let mut capturer = match SingleFrameCapturer::new(
        src_ox,
        src_oy,
        src_w,
        src_h,
        lora_w,
        lora_h,
        target_hwnd.map(|p| p as win32::HWND),
    ) {
        Ok(c) => c,
        Err(e) => {
            logx::error("VIDEO", &e);
            emit(UiEvent::Error(e.clone()));
            shared_state.set_live_status("Error", None, None);
            summary.error = Some(e);
            return summary;
        }
    };

    let sid = format!("lora_{}", &Uuid::new_v4().simple().to_string()[..12]);
    summary.session_id = Some(sid.clone());
    let live_label = format!("G4 LoRA ({})", health.model);
    shared_state.set_live_status("Live", Some(live_label.clone()), Some(sid.clone()));
    emit(UiEvent::Live {
        session_id: sid.clone(),
        status: format!("LoRA {:.0}ms", health.rtt_ms),
    });

    let force_kf = Arc::new(AtomicBool::new(false));
    let mut executor = CommandExecutor::new(
        lora_w,
        lora_h,
        src_ox,
        src_oy,
        src_w,
        src_h,
        target_hwnd.map(|p| p as win32::HWND),
        force_kf,
        stop_flag.clone(),
    );

    let max_steps = cfg.lora_max_steps.clamp(1, 100);
    let step_delay = Duration::from_millis(cfg.lora_step_delay_ms.clamp(100, 10_000));
    let mut current_prompt = cfg.prompt.trim().to_string();
    let mut pending_voice_wav: Option<Vec<u8>> = None;
    let mut fallback_prompt_before_voice: Option<String> = None;

    if let Some(ref wav_path) = cfg.audio_file {
        match std::fs::read(wav_path) {
            Ok(bytes) if !bytes.is_empty() => {
                logx::info(
                    "AUDIO",
                    &format!(
                        "Loaded initial WAV file {} ({} bytes)",
                        wav_path,
                        bytes.len()
                    ),
                );
                pending_voice_wav = Some(bytes);
            }
            Ok(_) => {
                let msg = format!("Audio file is empty: {}", wav_path);
                logx::error("AUDIO", &msg);
                emit(UiEvent::Error(msg.clone()));
                summary.error = Some(msg);
                return summary;
            }
            Err(e) => {
                let msg = format!("Failed reading --audio-file {}: {}", wav_path, e);
                logx::error("AUDIO", &msg);
                emit(UiEvent::Error(msg.clone()));
                summary.error = Some(msg);
                return summary;
            }
        }
    }

    if current_prompt.is_empty() && pending_voice_wav.is_none() && !cfg.interactive {
        let msg =
            "Custom LoRA headless mode requires a non-empty --prompt or --audio-file.".to_string();
        logx::error("LORA", &msg);
        emit(UiEvent::Error(msg.clone()));
        shared_state.set_live_status("Error", None, None);
        summary.error = Some(msg);
        return summary;
    }

    // Start live Win32 WaveIn adaptive-VAD voice listener in interactive mode (or when mic is enabled)
    let speaking_now = Arc::new(AtomicBool::new(false));
    let (voice_tx, mut voice_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let mut voice_listener = if cfg.interactive && cfg.enable_mic {
        Some(VoiceCommandListener::start(
            mic_enabled.clone(),
            mic_level.clone(),
            speaking_now.clone(),
            voice_tx,
        ))
    } else {
        None
    };

    let default_standby = if voice_listener.is_some() {
        "LoRA 就绪 · 请直接说话或输入指令（Esc 急停）"
    } else {
        "LoRA 就绪 · 请输入指令后按回车（Esc 急停）"
    };

    let mut history_lines: Vec<String> = Vec::new();
    let mut loop_guard = LoraLoopGuard::default();
    let mut total_bytes_sent: u64 = 0;
    let mut last_bgr: Option<Vec<u8>> = None;
    let mut last_had_pointer_click = false;
    let mut last_exec_screen_pos: Option<(i32, i32)> = None;
    let mut standby_banner = default_standby.to_string();
    let mut step: u32 = 0;

    if !current_prompt.is_empty() {
        logx::info(
            "LORA",
            &format!(
                "Task started (max_steps={}): {:?}",
                max_steps, current_prompt
            ),
        );
    }

    'outer: while !stop_flag.load(Ordering::Relaxed) {
        if let Some(limit) = cfg.timeout_secs {
            if t_start.elapsed().as_secs() >= limit {
                logx::info("LORA", &format!("Timeout ({}s) reached", limit));
                break;
            }
        }

        // Standby mode: NEVER fire blind clicks without an explicit spoken or typed user instruction
        if current_prompt.is_empty() && pending_voice_wav.is_none() {
            if !cfg.interactive {
                break;
            }
            emit(UiEvent::AiMessage(standby_banner.clone()));
            let mut shown_listening = false;
            loop {
                if stop_flag.load(Ordering::Relaxed) {
                    break 'outer;
                }
                if speaking_now.load(Ordering::Relaxed) && !shown_listening {
                    shown_listening = true;
                    emit(UiEvent::ActionUpdate("🎙️ 正在聆听…".to_string()));
                } else if !speaking_now.load(Ordering::Relaxed) && shown_listening {
                    shown_listening = false;
                }
                tokio::select! {
                    steer_opt = steer_rx.recv() => {
                        match steer_opt {
                            Some(new_prompt) => {
                                let trimmed = new_prompt.trim();
                                if !trimmed.is_empty() {
                                    current_prompt = trimmed.to_string();
                                    pending_voice_wav = None;
                                    fallback_prompt_before_voice = None;
                                    history_lines.clear();
                                    loop_guard.reset();
                                    last_bgr = None;
                                    last_had_pointer_click = false;
                                    last_exec_screen_pos = None;
                                    standby_banner = default_standby.to_string();
                                    step = 0;
                                    logx::info(
                                        "LORA",
                                        &format!(
                                            "Task started from standby (max_steps={}): {:?}",
                                            max_steps, current_prompt
                                        ),
                                    );
                                    emit(UiEvent::ActionUpdate(format!("执行: {}", current_prompt)));
                                    break;
                                }
                            }
                            None => break 'outer,
                        }
                    }
                    Some(wav_bytes) = voice_rx.recv() => {
                        pending_voice_wav = Some(wav_bytes);
                        fallback_prompt_before_voice = None;
                        history_lines.clear();
                        loop_guard.reset();
                        last_bgr = None;
                        last_had_pointer_click = false;
                        last_exec_screen_pos = None;
                        standby_banner = default_standby.to_string();
                        step = 0;
                        emit(UiEvent::ActionUpdate("🎙️ 正在识别语音指令…".to_string()));
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {}
                }
            }
        }

        // Instant speech-start freeze: if user is actively speaking right now, hold mouse & wait for utterance!
        if cfg.interactive && speaking_now.load(Ordering::Relaxed) && pending_voice_wav.is_none() {
            emit(UiEvent::ActionUpdate(
                "🎙️ 正在聆听新指令（已暂停鼠标）…".to_string(),
            ));
            while speaking_now.load(Ordering::Relaxed) && !stop_flag.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        }

        // Check mid-session typed steering before starting next step
        while let Ok(new_prompt) = steer_rx.try_recv() {
            let trimmed = new_prompt.trim();
            if !trimmed.is_empty() {
                logx::info("STEER", &format!("LoRA steer -> {:?}", trimmed));
                current_prompt = trimmed.to_string();
                pending_voice_wav = None;
                fallback_prompt_before_voice = None;
                history_lines.clear();
                loop_guard.reset();
                last_bgr = None;
                last_had_pointer_click = false;
                last_exec_screen_pos = None;
                step = 0;
                emit(UiEvent::ActionUpdate(format!("Steer: {}", trimmed)));
            }
        }

        // Check mid-session spoken voice barge-in (drain to newest utterance)
        let mut newest_voice: Option<Vec<u8>> = None;
        while let Ok(wav_bytes) = voice_rx.try_recv() {
            newest_voice = Some(wav_bytes);
        }
        if let Some(wav_bytes) = newest_voice {
            if !current_prompt.is_empty() {
                fallback_prompt_before_voice = Some(current_prompt.clone());
                current_prompt.clear();
            }
            pending_voice_wav = Some(wav_bytes);
            emit(UiEvent::ActionUpdate("🎙️ 正在识别新语音指令…".to_string()));
        }

        if pending_voice_wav.is_none() && step >= max_steps {
            let note = format!("已达最大步数({}) · 请说话或输入下一条指令", max_steps);
            logx::info("LORA", &note);
            if cfg.interactive {
                current_prompt.clear();
                standby_banner = note;
                continue;
            }
            break;
        }

        // Global Esc emergency kill switch
        if cfg.interactive && win32::is_escape_pressed() {
            executor.release_all();
            let note = "检测到 Esc 急停 · 已回到待命状态".to_string();
            logx::warn("LORA", &note);
            current_prompt.clear();
            pending_voice_wav = None;
            fallback_prompt_before_voice = None;
            last_exec_screen_pos = None;
            standby_banner = note;
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        }

        // Optional automated proof check
        if let Some(ref pf) = cfg.proof_file {
            if let Ok(raw) = std::fs::read_to_string(pf) {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v.get("verified").and_then(|b| b.as_bool()) == Some(true) {
                        logx::info("APP", "Proof verified=true! Stopping LoRA loop cleanly.");
                        summary.finished = true;
                        break;
                    }
                }
            }
        }

        let is_voice_turn = pending_voice_wav.is_some();
        if !is_voice_turn {
            step += 1;
        }
        let cursor_opt = target_hwnd.map(|_| (executor.cur_x, executor.cur_y));
        let bgr = match capturer.grab_bgr24_copy(cursor_opt) {
            Ok(b) => b,
            Err(e) => {
                logx::error("VIDEO", &format!("Frame capture failed: {}", e));
                summary.error = Some(e.clone());
                emit(UiEvent::Error(e));
                break;
            }
        };

        let last_mad = if is_voice_turn {
            None
        } else {
            last_bgr.as_ref().map(|prev| {
                frame_mad_bgr24(
                    prev,
                    &bgr,
                    lora_w as usize,
                    lora_h as usize,
                    Some((executor.cur_x, executor.cur_y)),
                )
            })
        };
        if let Some(mad) = last_mad {
            if let Some(reason) = loop_guard.note_screen_mad(mad, last_had_pointer_click) {
                logx::warn("LORA", &format!("{} (MAD={:.2})", reason, mad));
                if cfg.interactive {
                    current_prompt.clear();
                    last_exec_screen_pos = None;
                    standby_banner = reason.to_string();
                    continue;
                }
                summary.finished = true;
                break;
            }
        }

        let (mime, img_bytes) =
            capture::encode_bgr24_jpeg_or_png(&bgr, lora_w as usize, lora_h as usize);
        last_bgr = Some(bgr);
        total_bytes_sent += img_bytes.len() as u64;
        summary.frames_pushed += 1;
        summary.rtc_stats.frames_sent = summary.frames_pushed;
        summary.rtc_stats.bytes_sent = total_bytes_sent;

        let audio_b64_opt = pending_voice_wav.take().map(|wav| {
            total_bytes_sent += wav.len() as u64;
            summary.rtc_stats.bytes_sent = total_bytes_sent;
            lora::base64_encode(&wav)
        });

        let data_url = format!("data:{};base64,{}", mime, lora::base64_encode(&img_bytes));
        let step_instruction = if audio_b64_opt.is_some() && current_prompt.is_empty() {
            String::new()
        } else if history_lines.is_empty() {
            current_prompt.clone()
        } else {
            let recent: Vec<&str> = history_lines
                .iter()
                .rev()
                .take(6)
                .rev()
                .map(String::as_str)
                .collect();
            format!(
                "{}\n\nAlready executed steps on previous frames (do not repeat completed clicks; output done() if the goal is already complete):\n{}",
                current_prompt,
                recent.join("\n")
            )
        };

        if audio_b64_opt.is_some() {
            emit(UiEvent::ActionUpdate("🎙️ 正在理解语音与屏幕…".to_string()));
        } else {
            emit(UiEvent::ActionUpdate(format!("Step {} thinking…", step)));
        }
        let act = match lora::call_opendive_act(
            &endpoint,
            cfg.lora_api_key.as_deref(),
            proxy_override.as_deref(),
            &data_url,
            audio_b64_opt.as_deref(),
            &step_instruction,
            lora_w,
            lora_h,
            128,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                logx::error(
                    "LORA",
                    &format!("Step {} /v1/opendive/act failed: {}", step.max(1), e),
                );
                summary.error = Some(e.clone());
                emit(UiEvent::Error(e));
                break;
            }
        };

        summary.rtc_stats.rtt_ms = act.rtt_ms;
        shared_state.update_live_metrics(Some(act.rtt_ms), None);
        emit(UiEvent::Stats {
            rtt_ms: act.rtt_ms,
            frames_sent: summary.frames_pushed,
            bytes_sent: total_bytes_sent,
        });

        // Handle voice ASR result (stop words, noise rejection, or promoting recognized speech to active prompt)
        if audio_b64_opt.is_some() {
            if act.stop_requested {
                let note = format!("🎙️ 语音急停「{}」· 已待命", act.transcript);
                logx::info("VOICE", &note);
                current_prompt.clear();
                fallback_prompt_before_voice = None;
                last_exec_screen_pos = None;
                standby_banner = note;
                if cfg.interactive {
                    continue;
                }
                summary.finished = true;
                break;
            }

            if act.transcript.trim().is_empty() && current_prompt.is_empty() {
                if let Some(prev) = fallback_prompt_before_voice.take() {
                    // Brief room bump during an ongoing task -> ignore noise & continue previous task seamlessly!
                    logx::info(
                        "VOICE",
                        "Ignored non-speech ambient sound during active task",
                    );
                    current_prompt = prev;
                    continue;
                }
                logx::info("VOICE", "Ignored non-speech audio clip in standby");
                standby_banner = "未听清语音指令 · 请再说一次或输入文字".to_string();
                if cfg.interactive {
                    continue;
                }
                summary.finished = true;
                break;
            }

            if !act.transcript.trim().is_empty() {
                let heard = act.transcript.trim().to_string();
                logx::info("VOICE", &format!("Recognized speech -> {:?}", heard));
                current_prompt = heard.clone();
                fallback_prompt_before_voice = None;
                history_lines.clear();
                loop_guard.reset();
                last_had_pointer_click = false;
                last_exec_screen_pos = None;
                step = 1;
                emit(UiEvent::AiMessage(format!("🎙️ {}", heard)));
            }
        }

        let clean_dsl = act.raw_dsl.trim().to_string();
        logx::info(
            "LORA",
            &format!(
                "Step {} [{}] ({:.0}ms server / {:.0}ms RTT, {}+{} tok @ {:.1} tok/s, {} cmds, mad={:.1}): {}",
                step,
                act.model,
                act.latency_ms,
                act.rtt_ms,
                act.prompt_tokens,
                act.completion_tokens,
                act.tps,
                act.commands.len(),
                last_mad.unwrap_or(-1.0),
                clean_dsl.replace('\n', " ; ")
            ),
        );

        if !act.assistant_reply.trim().is_empty() {
            logx::info(
                "BRAIN",
                &format!("Reply -> {:?}", act.assistant_reply.trim()),
            );
        }

        if clean_dsl.is_empty() || act.commands.is_empty() {
            let reply_msg = if !act.assistant_reply.trim().is_empty() {
                format!("💬 {}", act.assistant_reply.trim())
            } else if !clean_dsl.is_empty() {
                clean_dsl.clone()
            } else {
                "已完成 · 请说话或输入下一条指令".to_string()
            };
            if cfg.interactive {
                standby_banner = reply_msg;
                current_prompt.clear();
                last_exec_screen_pos = None;
                continue;
            }
            emit(UiEvent::AiMessage(reply_msg));
            summary.finished = true;
            break;
        }

        // If user started speaking while this step was inferring on cloud, DO NOT execute stale clicks!
        if cfg.interactive && speaking_now.load(Ordering::Relaxed) {
            executor.release_all();
            logx::info(
                "VOICE",
                "User started speaking during inference -> skipping stale command batch",
            );
            if !current_prompt.is_empty() {
                fallback_prompt_before_voice = Some(current_prompt.clone());
                current_prompt.clear();
            }
            continue;
        }

        // Anti-oscillation / spatial-loop / repeat guard BEFORE touching mouse
        let primary_pt = LoraLoopGuard::extract_primary_point(&act.commands);
        if let Some(reason) = loop_guard.check_and_record(&clean_dsl, primary_pt, last_mad) {
            executor.release_all();
            logx::warn("LORA", &format!("Loop guard triggered: {}", reason));
            if cfg.interactive {
                current_prompt.clear();
                last_exec_screen_pos = None;
                standby_banner = reason.to_string();
                continue;
            }
            summary.finished = true;
            break;
        }

        // Check Esc & human mouse takeover right before executing OS pointer commands
        if cfg.interactive && win32::is_escape_pressed() {
            executor.release_all();
            let note = "检测到 Esc 急停 · 已回到待命状态".to_string();
            logx::warn("LORA", &note);
            current_prompt.clear();
            last_exec_screen_pos = None;
            standby_banner = note;
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        }
        if target_hwnd.is_none() && cfg.interactive {
            if let (Some((lx, ly)), Some((cx, cy))) =
                (last_exec_screen_pos, current_screen_cursor())
            {
                if (cx - lx).abs() > 140 || (cy - ly).abs() > 140 {
                    executor.release_all();
                    let note = "检测到人工移动鼠标 · 已暂停操控并待命".to_string();
                    logx::warn(
                        "LORA",
                        &format!(
                            "Human mouse takeover detected (expected ~{},{}, actual {},{})",
                            lx, ly, cx, cy
                        ),
                    );
                    current_prompt.clear();
                    last_exec_screen_pos = None;
                    standby_banner = note;
                    continue;
                }
            }
        }

        let mut saw_finish = false;
        let mut step_did_pointer = false;
        for cmd in &act.commands {
            if stop_flag.load(Ordering::Relaxed) || (cfg.interactive && win32::is_escape_pressed())
            {
                break;
            }
            let raw_t = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if raw_t.contains("click") || raw_t.contains("move") || raw_t.contains("drag") {
                step_did_pointer = true;
            }
            let outcome = executor.execute(cmd);
            summary.commands_executed += 1;
            logx::info(
                "CMD",
                &format!(
                    "lora step={} -> {} [{}]",
                    step, outcome.summary, outcome.status
                ),
            );
            shared_state.update_live_metrics(None, Some(outcome.summary.clone()));
            emit(UiEvent::ActionUpdate(outcome.summary));
            if let Some(note) = outcome.ui_note {
                emit(UiEvent::AiMessage(note));
            }
            if outcome.finish {
                saw_finish = true;
                break;
            }
        }
        last_had_pointer_click = step_did_pointer;
        if target_hwnd.is_none() && step_did_pointer {
            last_exec_screen_pos = current_screen_cursor();
        }
        history_lines.push(format!(
            "- Step {}: {}",
            step,
            clean_dsl.replace('\n', "; ")
        ));

        if saw_finish || act.task_done {
            if cfg.interactive {
                current_prompt.clear();
                last_exec_screen_pos = None;
                standby_banner = if !act.assistant_reply.trim().is_empty() {
                    format!("✓ {}", act.assistant_reply.trim())
                } else {
                    "任务完成 · 请说话或输入下一条指令".to_string()
                };
                continue;
            }
            summary.finished = true;
            break;
        }

        // Wait briefly for target UI to update while polling Esc / Stop / Speech / Steer every 50ms
        let delay_deadline = Instant::now() + step_delay;
        while Instant::now() < delay_deadline {
            if stop_flag.load(Ordering::Relaxed) {
                break 'outer;
            }
            if cfg.interactive && speaking_now.load(Ordering::Relaxed) {
                emit(UiEvent::ActionUpdate(
                    "🎙️ 正在聆听新指令（已暂停鼠标）…".to_string(),
                ));
                break;
            }
            if cfg.interactive && win32::is_escape_pressed() {
                let note = "检测到 Esc 急停 · 已回到待命状态".to_string();
                logx::warn("LORA", &note);
                current_prompt.clear();
                pending_voice_wav = None;
                fallback_prompt_before_voice = None;
                last_exec_screen_pos = None;
                standby_banner = note;
                break;
            }
            let rem = delay_deadline.saturating_duration_since(Instant::now());
            let slice = rem.min(Duration::from_millis(50));
            tokio::select! {
                steer_opt = steer_rx.recv() => {
                    match steer_opt {
                        Some(new_prompt) => {
                            let trimmed = new_prompt.trim();
                            if !trimmed.is_empty() {
                                current_prompt = trimmed.to_string();
                                pending_voice_wav = None;
                                fallback_prompt_before_voice = None;
                                history_lines.clear();
                                loop_guard.reset();
                                last_bgr = None;
                                last_had_pointer_click = false;
                                last_exec_screen_pos = None;
                                step = 0;
                                logx::info("STEER", &format!("LoRA steer -> {:?}", current_prompt));
                                emit(UiEvent::ActionUpdate(format!("Steer: {}", current_prompt)));
                                break;
                            }
                        }
                        None => {
                            if cfg.interactive {
                                break 'outer;
                            }
                        }
                    }
                }
                Some(wav_bytes) = voice_rx.recv() => {
                    if !current_prompt.is_empty() {
                        fallback_prompt_before_voice = Some(current_prompt.clone());
                        current_prompt.clear();
                    }
                    pending_voice_wav = Some(wav_bytes);
                    emit(UiEvent::ActionUpdate("🎙️ 正在识别新语音指令…".to_string()));
                    break;
                }
                _ = tokio::time::sleep(slice) => {}
            }
        }
    }

    if let Some(mut vl) = voice_listener.take() {
        vl.stop();
    }

    // One final proof check & optional snapshot save after the last command settles
    if let Some(ref pf) = cfg.proof_file {
        if let Ok(raw) = std::fs::read_to_string(pf) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.get("verified").and_then(|b| b.as_bool()) == Some(true) {
                    summary.finished = true;
                }
            }
        }
    }
    if let Some(ref save_path) = cfg.save_frame {
        let cursor_opt = target_hwnd.map(|_| (executor.cur_x, executor.cur_y));
        if let Ok(fresh) = capturer.grab_bgr24_copy(cursor_opt) {
            last_bgr = Some(fresh);
        }
        if let Some(ref bgr) = last_bgr {
            match capture::save_bgr24_png_file(save_path, bgr, lora_w as usize, lora_h as usize) {
                Ok(_) => logx::info("VIDEO", &format!("Saved snapshot -> {}", save_path)),
                Err(e) => logx::warn("VIDEO", &format!("Failed saving snapshot: {}", e)),
            }
        }
    }

    summary.elapsed_s = t_start.elapsed().as_secs_f64();
    if summary.error.is_some() {
        shared_state.set_live_status("Error", None, None);
    } else if summary.finished {
        shared_state.set_live_status("Done", None, None);
        emit(UiEvent::Finished("Done".to_string()));
    } else if stop_flag.load(Ordering::Relaxed) {
        shared_state.set_live_status("Stopped", None, None);
        emit(UiEvent::Finished("Stopped".to_string()));
    } else {
        shared_state.set_live_status("Done", None, None);
        emit(UiEvent::Finished("Max steps reached".to_string()));
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_loop_guard_catches_two_spot_ping_pong_with_jitter() {
        let mut g = LoraLoopGuard::default();
        // Reproduces exact real-world top-right loop from opendive.log:
        // (1252,32) -> (1270,53) -> (1260,32) -> (1260,59)
        assert!(g
            .check_and_record("move(978,45)\nclick(978,45,left,1)", Some((1252, 32)), None)
            .is_none());
        assert!(g
            .check_and_record(
                "move(992,74)\nclick(992,74,left,1)",
                Some((1270, 53)),
                Some(4.0)
            )
            .is_none());
        assert!(g
            .check_and_record(
                "move(984,45)\nclick(984,45,left,1)",
                Some((1260, 32)),
                Some(4.0)
            )
            .is_none());
        assert!(g
            .check_and_record(
                "move(984,82)\nclick(984,82,left,1)",
                Some((1260, 59)),
                Some(4.0)
            )
            .is_some());
    }

    #[test]
    fn test_loop_guard_catches_exact_period_two() {
        let mut g = LoraLoopGuard::default();
        assert!(g
            .check_and_record("click(100,100)", Some((100, 100)), None)
            .is_none());
        assert!(g
            .check_and_record("click(500,500)", Some((500, 500)), Some(5.0))
            .is_none());
        assert!(g
            .check_and_record("click(100,100)", Some((100, 100)), Some(5.0))
            .is_none());
        assert!(g
            .check_and_record("click(500,500)", Some((500, 500)), Some(5.0))
            .is_some());
    }

    #[test]
    fn test_loop_guard_allows_normal_multistep_flow() {
        let mut g = LoraLoopGuard::default();
        assert!(g
            .check_and_record("click(241,327)", Some((308, 235)), None)
            .is_none());
        assert!(g
            .check_and_record("click(344,584)", Some((440, 420)), Some(8.0))
            .is_none());
        assert!(g
            .check_and_record("text(\"SKY-2463\")", None, Some(3.0))
            .is_none());
        assert!(g
            .check_and_record("click(758,584)", Some((970, 420)), Some(6.0))
            .is_none());
    }

    #[test]
    fn test_loop_guard_catches_stagnant_clicks() {
        let mut g = LoraLoopGuard::default();
        assert!(g.note_screen_mad(0.3, true).is_none());
        assert!(g.note_screen_mad(0.4, true).is_some());
    }
}

const REVIEW_REPLACEMENT:&str="只在当前浏览器网页顶部的普通搜索框内，点击并选中已有搜索词，停下等待新词。若无法确定搜索框则停止。";
fn review_current(turn:u64,now:u64,generation:u64,current:u64,age:Duration,idle:bool)->bool{
 turn>0&&turn==now&&generation==current&&age<Duration::from_secs(45)&&idle
}
#[test]fn stale_or_busy_review_cannot_submit(){
 assert!(review_current(1,1,0,0,Duration::ZERO,true));
 assert!(!review_current(1,2,0,0,Duration::ZERO,true));
 assert!(!review_current(1,1,0,1,Duration::ZERO,true));
 assert!(!review_current(1,1,0,0,Duration::from_secs(45),true));
 assert!(!review_current(1,1,0,0,Duration::ZERO,false));
}
