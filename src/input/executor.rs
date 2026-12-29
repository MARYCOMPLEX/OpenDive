//! Full Skydive `computer.commands` Win32 desktop & targeted-window executor engine.
//! 100% aligned with official `Skydive.exe` (`DesktopPointer.swift`, `DesktopKeyboardWindows.swift`,
//! `DesktopCommandRunner.swift`, `DisplayFrameFence.swift`, `ClickPacing.swift`):
//! - 125 Hz (`8 ms`) dual-curve pointer physics: critically-damped spring (`omega=7`) for free moves
//!   and cubic Hermite smoothstep (`3t^2 - 2t^3`) for stateful/path drags with optional `speed`.
//! - Both `path` / `points` / `from`+`to` multi-waypoint drags AND stateful `drag` -> `move` -> `release`.
//! - Idempotent `maximize` / `minimize` / `restore` (`IsZoomed` / `IsIconic` + `WM_SYSCOMMAND` fallback).
//! - truthful pointer commit and cancellation; OS rejection never triggers an alternate implicit click.
//! - `DisplayFrameFence` (`72 ms` UI settle + fresh post-action RTP frame barrier) on `inspect`.
//! - `collapseSleep` (`sleep_mode: "elapsed_credit"`, bare `sleep` default `32 ms`).
//! - Self-window (`PILL_HWND` / `EDIT_HWND`) click-through & keyboard focus guard.

use crate::core::accounts::SharedAppState;
use crate::core::logx;
use crate::core::safety::{
    assess_command_risk, make_review_id, AuditDecision, AuditSource, PendingReview, RiskLevel,
};
use crate::input::application_open::{self, App};
use crate::input::keymap::{is_extended_vk, map_vk, send_inputs};
use crate::input::pointer_guard::{self, PointerPin, WindowStamp};
use crate::input::protocol::{
    extract_str_list, now_ntp_ms, read_f64_any, read_i32_any, resolve_coord_scaled, ExecOutcome,
};
use crate::media::capture::{FenceSyncReport, FrameFence};
use crate::media::frame_authority::{FrameAuthority, Record};
use crate::platform::win32;
use crate::ui;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LN_7: f64 = 1.945_910_149_055_313_2;
const SPRING_NORM: f64 = 0.992_704_944_275_563_9; // 1 - 8 * exp(-7)
const BALANCED_RATE_PT_PER_S: f64 = 5200.0;
const DEFAULT_GAME_DRAG_SPEED_PT_PER_S: f64 = 2600.0;

/// RAII guard that makes OpenDive's own topmost floating pill + edit window `WS_EX_TRANSPARENT`
/// click-through for the entire duration of synthetic desktop operations so `WindowFromPoint`
/// and `SendInput` never hit OpenDive's invisible `WDA_EXCLUDEFROMCAPTURE` surface.
struct PillPassthroughGuard {
    active: bool,
}

impl PillPassthroughGuard {
    fn enter(enable: bool) -> Self {
        if enable {
            ui::set_pill_click_through(true);
        }
        Self { active: enable }
    }
}

impl Drop for PillPassthroughGuard {
    fn drop(&mut self) {
        if self.active {
            ui::set_pill_click_through(false);
        }
    }
}

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
enum PointerFault{Cancelled,Takeover,Failed(&'static str),Partial(&'static str)}
type MoveResult=Result<(),PointerFault>; // Ok is Reached, never a cancelled path.
#[cfg(test)]
#[derive(Default)]
struct PointerTestHooks {
 trace:std::cell::RefCell<Vec<&'static str>>, moves:usize,
 cancel_after_movecount:Option<usize>,cancel_after_down:bool,cancel_after_up:bool,
 fail_up:bool,fail_move:bool,target_changed:bool,scroll_cancel_after_first:bool,
}
pub struct CommandExecutor {
    /// Capture frame dimensions sent to the model (e.g. 1280x720)
    pub frame_w: i32,
    pub frame_h: i32,
    /// Actual OS target dimensions (e.g. 1920x1080 on full desktop, or 1280x720 for a window)
    pub screen_w: i32,
    pub screen_h: i32,
    pub screen_origin_x: i32,
    pub screen_origin_y: i32,
    /// Optional targeted Win32 window (uses coordinate `PostMessageW`)
    pub target_hwnd: Option<win32::HWND>,
    focused_hwnd: Option<win32::HWND>,
    /// Current cursor position in *frame* coordinates (`0..frame_w`, `0..frame_h`)
    pub cur_x: i32,
    pub cur_y: i32,
    held_keys: HashSet<u16>,
    held_key_pins:HashMap<u16,Option<WindowStamp>>,
    held_buttons: HashSet<String>,
    held_button_pins: HashMap<String,PointerPin>,
    initial_target: Option<WindowStamp>,
    pub commit_gate: Arc<Mutex<()>>,
    pub active_server_turn:u64,
    pub server_cancel_through: Option<Arc<AtomicU64>>,
    pub custom_safety:bool,
    pub(crate) frame_authority:Option<Arc<FrameAuthority>>,
    active_frame:Option<Record>,
    physical_deliveries:std::cell::Cell<u64>,
    pointer_visual_committed:bool,
    #[cfg(test)] hooks:PointerTestHooks,
    pub force_keyframe: Arc<AtomicBool>,
    pub frame_fence: Option<Arc<FrameFence>>,
    pub cancel_flag: Arc<AtomicBool>,
    pub replace_epoch: Option<Arc<AtomicU64>>,
    pub active_epoch: u64,
    /// Accumulated request/reply RTT credit for official `collapseSleep` (`sleep_mode: "elapsed_credit"`)
    pub rtt_credit_ms: u64,
    /// Last OS screen coordinate `(sx, sy, instant)` injected by OpenDive, used for 8ms human takeover detection
    pub last_injected_screen_pos: Option<(i32, i32, std::time::Instant)>,
    pub takeover_coords: Option<(i32, i32, i32, i32)>,
    /// Tracks whether pre-action raw `BGR24` baseline has already been snapshotted for the current turn before `inspect`
    pub has_pending_action_baseline: bool,
    pub dry_run: bool,
    pub shared_state: Option<Arc<SharedAppState>>,
    pub interactive_mode: bool,
}

unsafe impl Send for CommandExecutor {}

impl CommandExecutor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        frame_w: i32,
        frame_h: i32,
        screen_origin_x: i32,
        screen_origin_y: i32,
        screen_w: i32,
        screen_h: i32,
        target_hwnd: Option<win32::HWND>,
        force_keyframe: Arc<AtomicBool>,
        cancel_flag: Arc<AtomicBool>,
    ) -> Self {
        Self {
            frame_w: frame_w.max(1),
            frame_h: frame_h.max(1),
            screen_w: screen_w.max(1),
            screen_h: screen_h.max(1),
            screen_origin_x,
            screen_origin_y,
            target_hwnd,
            focused_hwnd: target_hwnd,
            cur_x: frame_w / 2,
            cur_y: frame_h / 2,
            held_keys: HashSet::new(),
            held_key_pins:HashMap::new(),
            held_buttons: HashSet::new(),
            held_button_pins: HashMap::new(),
            initial_target:target_hwnd.and_then(WindowStamp::sample),
            commit_gate:Arc::new(Mutex::new(())),
            active_server_turn:0,server_cancel_through:None,custom_safety:false,
            frame_authority:None,active_frame:None,physical_deliveries:std::cell::Cell::new(0),pointer_visual_committed:false,
            #[cfg(test)] hooks:PointerTestHooks::default(),
            force_keyframe,
            frame_fence: None,
            cancel_flag,
            replace_epoch: None,
            active_epoch: 0,
            rtt_credit_ms: 0,
            last_injected_screen_pos: None,
            takeover_coords: None,
            has_pending_action_baseline: false,
            dry_run: std::env::var("OPENDIVE_DRY_RUN")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            shared_state: None,
            interactive_mode: false,
        }
    }

    pub fn is_interrupted(&self) -> bool {
        if self.cancel_flag.load(Ordering::Acquire) || (self.active_server_turn>0&&self.server_cancel_through.as_ref().is_some_and(|b|b.load(Ordering::Acquire)>=self.active_server_turn)) {
            return true;
        }
        if let Some(ref ep) = self.replace_epoch {
            if ep.load(Ordering::Acquire) != self.active_epoch {
                return true;
            }
        }
        false
    }

    /// Checks whether the human user physically moved the OS cursor `> 135 px` away from the last
    /// coordinate injected by OpenDive within the active control window (`2.5s`).
    /// If detected, immediately releases all held buttons/keys within 8ms so OpenDive never fights the user!
    pub fn check_human_mouse_takeover(&mut self) -> Option<(i32, i32, i32, i32)> {
        if self.dry_run || self.target_hwnd.is_some() {
            return None;
        }
        let (ex, ey, ts) = self.last_injected_screen_pos?;
        if ts.elapsed() > Duration::from_millis(2500) {
            self.last_injected_screen_pos = None;
            return None;
        }
        let mut pt = win32::POINT::default();
        if unsafe { win32::GetCursorPos(&mut pt) } == 0 {
            return None;
        }
        let dist = ((pt.x - ex) as f64).hypot((pt.y - ey) as f64);
        if dist > 135.0 {
            let info = (ex, ey, pt.x, pt.y);
            self.last_injected_screen_pos = None;
            self.takeover_coords = Some(info);
            self.release_all();
            return Some(info);
        }
        None
    }

    pub fn clear_takeover_tracking(&mut self) {
        self.last_injected_screen_pos = None;
        self.takeover_coords = None;
    }

    pub fn reset_action_baseline_flag(&mut self) {
        self.has_pending_action_baseline = false;
    }

    /// Convert frame coordinate (`0..frame_w`) to OS screen coordinate.
    pub fn frame_to_screen(&self, fx: i32, fy: i32) -> (i32, i32) {
        let cx = fx.clamp(0, self.frame_w - 1);
        let cy = fy.clamp(0, self.frame_h - 1);
        let sx = self.screen_origin_x
            + ((cx as f64 / self.frame_w.max(1) as f64) * self.screen_w as f64).round() as i32;
        let sy = self.screen_origin_y
            + ((cy as f64 / self.frame_h.max(1) as f64) * self.screen_h as f64).round() as i32;
        (
            sx.clamp(
                self.screen_origin_x,
                self.screen_origin_x + self.screen_w - 1,
            ),
            sy.clamp(
                self.screen_origin_y,
                self.screen_origin_y + self.screen_h - 1,
            ),
        )
    }

    fn exact_window_command(&mut self,cmd:&Value,op:&str,target:&str,pt:Option<(i32,i32)>)->ExecOutcome{
        let result=(||->Result<(),PointerFault>{
            let a=self.frame_authority.as_ref().ok_or(PointerFault::Failed("observation_ref_required"))?;
            let r=self.active_frame.as_ref().ok_or(PointerFault::Failed("observation_ref_required"))?;
            let focus=matches!(op,"focus"|"activate");
            let app=App::from_alias(target);
            let explicit=if focus&&self.target_hwnd.is_none(){application_open::authority(cmd.get("application_open_authority"),self.active_server_turn,target)}else{None};
            if cmd.get("application_open_authority").is_some()&&explicit.is_none(){return Err(PointerFault::Failed("application_open_authority_invalid"))}
            let mut unique_known=false;
            let mut existing=None;
            let visual=cmd.get("visual_caption").is_some();
            let mut caption_pin=None;
            if visual {
                let deny=PointerFault::Failed("visual_caption_unverified");
                if cmd["visual_caption"]!=true || focus || target.trim().is_empty() || self.target_hwnd.is_some()
                    || !cmd["x"]["absolute"].is_u64() || !cmd["y"]["absolute"].is_u64(){return Err(deny)}
                let pin=self.target_pin(self.checked_xy(cmd)?,true)?;
                self.verify_point_visual(&pin)?;
                let Some(root)=pin.root.as_ref() else{return Err(deny)};
                if !a.verify_window_reference(r,root.hwnd(),Some(pin.screen)) || !caption_hit(root.hwnd(),pin.screen,op){return Err(deny)}
                if let Some(app)=app {
                    let candidates=a.visible_windows(r).into_iter().filter(|s|app_matches_stamp(app,s)).collect::<Vec<_>>();
                    if !candidates.is_empty() && !candidates.contains(root){return Err(deny)}
                }
                existing=Some(root.clone());
                caption_pin=Some(pin);
            } else if let Some(app)=app {
                let mut matches=a.visible_windows(r).into_iter().filter(|s|app_matches_stamp(app,s)).collect::<Vec<_>>();
                crate::core::logx::info("TARGET",&format!("op={op} app={app:?} verified_windows={}",matches.len()));
                if matches.len()>1{
                    matches.retain(|x|a.verify_window_reference(r,x.hwnd(),pt));
                    if matches.len()!=1{return Err(PointerFault::Failed(if !focus && self.target_hwnd.is_none(){"window_visual_required"}else{"application_target_ambiguous"}))}
                }
                if let Some(stamp)=matches.pop(){unique_known=true;existing=Some(stamp);}
            }
            if existing.is_none() && explicit.is_none(){
                if !focus && !is_active_window_alias(target.trim()) && self.target_hwnd.is_none(){
                    return Err(PointerFault::Failed("window_visual_required"))
                }
                if app.is_some(){return Err(PointerFault::Failed("observation_target_changed_or_unavailable"))}
                let h=find_window_by_target_or_active(target,pt).ok_or(PointerFault::Failed("observation_target_changed_or_unavailable"))?;
                existing=a.verify_visible_window(r,h);
            }
            let pt=caption_pin.as_ref().map(|p|p.screen).or(pt);
            if let Some(stamp)=existing{
                let h=stamp.hwnd();
                if self.target_hwnd.is_some_and(|t|t!=h){return Err(PointerFault::Failed("observation_target_changed_or_unavailable"))}
                if !unique_known&&!a.verify_window_reference(r,h,pt){return Err(PointerFault::Failed("observation_target_ambiguous"))}
                let gate=self.commit_gate.clone();let _g=gate.lock().map_err(|_|PointerFault::Failed("commit_gate_failed"))?;
                if self.is_interrupted(){return Err(PointerFault::Cancelled)}
                if a.verify_visible_window(r,h).as_ref()!=Some(&stamp)||(!unique_known&&!a.verify_window_reference(r,h,pt)){return Err(PointerFault::Failed("observation_target_changed_or_unavailable"))}
                // Known named app must remain the same verified resolved executable/root.
                if unique_known&&!app.is_some_and(|app|app_matches_stamp(app,&stamp)){return Err(PointerFault::Failed("application_target_ambiguous"))}
                if let Some(pin)=caption_pin.as_ref(){
                    let live=self.target_pin(pin.frame,true)?;
                    if live.root!=pin.root || live.screen!=pin.screen || !caption_hit(h,live.screen,op) || self.is_interrupted(){
                        return Err(PointerFault::Failed("visual_caption_unverified"))
                    }
                    crate::core::logx::info("TARGET",&format!("visual caption verified op={op} frame={:?}",pin.frame));
                }
                let ok=unsafe{match op{
                    "focus"|"activate"=>win32::SetForegroundWindow(h)!=0,
                    "maximize"=>win32::PostMessageW(h,win32::WM_SYSCOMMAND,win32::SC_MAXIMIZE,0)!=0,
                    "minimize"=>win32::PostMessageW(h,win32::WM_SYSCOMMAND,win32::SC_MINIMIZE,0)!=0,
                    "restore"=>win32::PostMessageW(h,win32::WM_SYSCOMMAND,win32::SC_RESTORE,0)!=0,
                    _=>false}};
                if !ok{return Err(PointerFault::Failed("input_rejected"))}
                self.mark_delivery();a.invalidate_action_references();return Ok(())
            }
            // Only the authoritative user-open event, never model-only focus, may reach
            // an installed or minimized/hidden known app outside of the visual reference.
            let app=explicit.ok_or(PointerFault::Failed("application_open_authority_required"))?;
            let candidates=known_app_windows(app)?;
            if candidates.len()>1{return Err(PointerFault::Failed("application_target_ambiguous"))}
            let path=if candidates.is_empty(){Some(application_open::installed_path(app).map_err(PointerFault::Failed)?)}else{None};
            let gate=self.commit_gate.clone();let _g=gate.lock().map_err(|_|PointerFault::Failed("commit_gate_failed"))?;
            if self.is_interrupted(){return Err(PointerFault::Cancelled)}
            if !a.geometry_current(r){return Err(PointerFault::Failed("observation_geometry_changed"))}
            // Re-resolve native identity/ambiguity immediately before the sole commit.
            if known_app_windows(app)?!=candidates{return Err(PointerFault::Failed("application_target_changed"))}
            let ok=if let Some(stamp)=candidates.first(){application_open::focus_existing(stamp,app)}
                else if let Some(path)=path{if application_open::installed_path(app).ok().as_ref()!=Some(&path){return Err(PointerFault::Failed("application_target_changed"))}application_open::spawn_exact(app,&path)}
                else{false};
            if !ok{return Err(PointerFault::Failed("input_rejected"))}
            self.mark_delivery();a.invalidate_action_references();Ok(())
        })();
        match result{Ok(())=>ExecOutcome::ok(format!("{} (native requested; awaiting evidence)",op)),Err(e)=>self.pointer_failure(e,None)}
    }
    fn mark_delivery(&self){if !self.dry_run{self.physical_deliveries.set(self.physical_deliveries.get().saturating_add(1));}}
    fn exact_geometry_ok(&self)->bool{
        match (&self.frame_authority,&self.active_frame){(Some(a),Some(r))=>a.geometry_current(r),(Some(_),None)=>false,_=>true}
    }
    fn exact_foreground_ok(&self)->bool{
        match (&self.frame_authority,&self.active_frame){(Some(a),Some(r))=>a.verify_foreground(r),(Some(_),None)=>false,_=>true}
    }
    fn verify_point_visual(&self,pin:&PointerPin)->MoveResult{
        if self.is_interrupted(){return Err(PointerFault::Cancelled)}
        match (&self.frame_authority,&self.active_frame){
           (Some(a),Some(r))=>{if !a.verify_target(r,pin,||self.is_interrupted()){return Err(if self.is_interrupted(){PointerFault::Cancelled}else{PointerFault::Failed("observation_target_changed_or_unavailable")})}},
           (Some(_),None)=>return Err(PointerFault::Failed("observation_ref_required")),
           _=>{}
        }
        Ok(())
    }
    pub fn execute_bound(&mut self,cmd:&Value,reference:Option<&Value>)->ExecOutcome{
        self.active_frame=None;self.pointer_visual_committed=false;
        let t=cmd["type"].as_str().unwrap_or("").trim_start_matches("computer.");
        let act=matches!(t,"move"|"click"|"double_click"|"right_click"|"middle_click"|"drag"|"scroll"|"hold"|"press"|"key"|"hotkey"|"keys"|"text"|"type"|"focus"|"activate"|"maximize"|"minimize"|"restore");
        if act{
            if let Some(ref a)=self.frame_authority{
                let Some(r)=reference.and_then(|v|a.lookup(v))else{return self.pointer_failure(PointerFault::Failed("observation_ref_unavailable"),None)};
                if !a.geometry_current(&r){return self.pointer_failure(PointerFault::Failed("observation_geometry_changed"),None)}
                let g=&r.reference.geometry;
                if g.frame_width!=self.frame_w||g.frame_height!=self.frame_h||g.source_width<=0||g.source_height<=0{
                    return self.pointer_failure(PointerFault::Failed("observation_geometry_invalid"),None);
                }
                self.screen_origin_x=g.origin_x;self.screen_origin_y=g.origin_y;self.screen_w=g.source_width;self.screen_h=g.source_height;
                if self.target_hwnd.is_some(){
                    let target=a.target_stamp(&r);
                    if !self.initial_target.as_ref().zip(target.as_ref()).is_some_and(|(old,new)|old.identity_eq(new)){
                        return self.pointer_failure(PointerFault::Failed("observation_target_changed_or_unavailable"),None);
                    }
                    self.initial_target=target;
                }
                self.active_frame=Some(r);
            }
        }
        let count=self.physical_deliveries.get();
        let mut result=self.execute(cmd);
        if act&&result.status=="succeeded"{
            let mut output=result.output.take().unwrap_or_else(||json!({}));
            if self.dry_run{output["simulated"]=json!(true);}
            else if self.physical_deliveries.get()>count{output["commit_state"]=json!("committed");}
            else if output["field_value_verified"]==true && output["already_matched"]==true && output["submitted"]==false{output["commit_state"]=json!("no_op_verified");}
            else {output["commit_state"]=json!("not_confirmed");}
            result.output=Some(output);
        }
        self.active_frame=None;
        result
    }
    pub fn execute(&mut self, cmd: &Value) -> ExecOutcome {
        if self.is_interrupted() {
            return ExecOutcome {
                status: "interrupted",
                summary: "interrupted".to_string(),
                finish: false,
                ui_note: None,
                code:Some("cancelled_before_commit"),
                output:Some(json!({"not_executed":true,"reason":"cancelled_before_commit"})),
            };
        }

        let raw_type = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ctype = raw_type.strip_prefix("computer.").unwrap_or(raw_type);

        self.takeover_coords = None;
        let is_physical_input = matches!(
            ctype,
            "move"
                | "click"
                | "double_click"
                | "right_click"
                | "middle_click"
                | "drag"
                | "scroll"
                | "hold"
                | "press"
                | "hotkey"
                | "text"
        );
        fn takeover_outcome(info: (i32, i32, i32, i32)) -> ExecOutcome {
            let (ex, ey, ax, ay) = info;
            ExecOutcome {
                status: "interrupted",
                summary: format!("user_takeover(expected={},{}, actual={},{})", ex, ey, ax, ay),
                finish: false,
                ui_note: Some("🤚 检测到人工移动鼠标 · 已立即让出控制权".to_string()),
                code: Some("user_takeover"),
                output: Some(json!({ "reason": "human_mouse_takeover" })),
            }
        }

        if is_physical_input {
            if let Some(info) = self.check_human_mouse_takeover() {
                return takeover_outcome(info);
            }
            // Local High-Risk Action Audit Guard (interactive desktop mode only; never blocks headless/dry-run/unit tests)
            if self.interactive_mode && !self.dry_run && self.target_hwnd.is_none() {
                if let Some(ref shared) = self.shared_state {
                    let policy = shared
                        .store
                        .lock()
                        .map(|s| s.settings().safety_policy)
                        .unwrap_or_else(|_| "high_risk".to_string());
                    let fg = unsafe { win32::GetForegroundWindow() };
                    let fg_title = window_title_raw(fg);
                    let fg_exe = window_exe_norm(fg);
                    let fg_cls = window_class_norm(fg);
                    let fg_app = canonical_app_alias(&fg_exe, &fg_cls, &fg_title.to_ascii_lowercase());
                    if let Some(risk) = assess_command_risk(cmd, &fg_app, &fg_title, &policy) {
                        if !shared.reviews.is_category_bypassed(&risk.category) {
                            let target_frame_xy = if cmd.get("x").is_some() || cmd.get("y").is_some() {
                                Some(self.resolve_xy(cmd, self.cur_x, self.cur_y))
                            } else {
                                None
                            };
                            let target_screen_xy = target_frame_xy.map(|(fx, fy)| self.frame_to_screen(fx, fy));
                            let now_u = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let rev = PendingReview {
                                id: make_review_id("guard"),
                                source: AuditSource::LocalGuard,
                                risk_level: risk.level,
                                title: risk.title.clone(),
                                action_label: risk.action_label.clone(),
                                detail: risk.detail.clone(),
                                command_preview: risk.command_preview.clone(),
                                target_frame_xy,
                                target_screen_xy,
                                countdown_ms: None,
                                require_explicit: true,
                                allow_label: "放行一次 (Tab)".to_string(),
                                deny_label: "拦截取消 (Esc)".to_string(),
                                alternative_label: None,
                                created_unix: now_u,
                            };
                            let dec = shared.reviews.request_blocking(
                                rev,
                                Duration::from_secs(90),
                                || self.is_interrupted(),
                            );
                            if dec == AuditDecision::ApprovedSession {
                                shared.reviews.mark_category_bypassed(&risk.category);
                            } else if !dec.is_allow() {
                                return ExecOutcome {
                                    status: "interrupted",
                                    summary: format!("high_risk_blocked({})", risk.category),
                                    finish: false,
                                    ui_note: Some(format!("🛡️ 高危操作已被拦截：{}", risk.title)),
                                    code: Some("review_cancelled"),
                                    output: Some(json!({
                                        "review": dec.review_wire_value(),
                                        "not_executed": true,
                                        "risk_category": risk.category,
                                    })),
                                };
                            }
                        }
                    }
                }
            }
        }

        let needs_passthrough = matches!(
            ctype,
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
        );
        if needs_passthrough && !self.has_pending_action_baseline {
            if let Some(ref fence) = self.frame_fence {
                fence.snapshot_action_baseline(Some((self.cur_x, self.cur_y)));
            }
            self.has_pending_action_baseline = true;
        }
        let do_pass = needs_passthrough && !self.dry_run && self.target_hwnd.is_none();
        let _pill_guard = PillPassthroughGuard::enter(do_pass);

        match ctype {
            "move" => {
                let (nx,ny)=match self.checked_xy(cmd){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,None)};
                if self.frame_authority.is_some(){let p=match self.target_pin((nx,ny),false){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,Some((nx,ny)))};if let Err(e)=self.verify_point_visual(&p){return self.pointer_failure(e,Some((nx,ny)))}}
                let speed=read_f64_any(cmd,&["speed","rate"]).filter(|&x|x>=1.0);
                match self.do_move_with_speed(nx,ny,speed){Ok(())=>ExecOutcome::ok(format!("move({},{})",self.cur_x,self.cur_y)),Err(e)=>self.pointer_failure(e,Some((nx,ny)))}
            }
            "click" | "double_click" | "right_click" | "middle_click" => {
                if !self.dry_run && self.target_hwnd.is_none() && cmd.get("x").is_none() && cmd.get("y").is_none() {
                    self.sync_actual_frame();
                }
                let pt=match self.checked_xy(cmd){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,None)};
                let pin=match self.commit_pin(pt){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,Some(pt))};
                if let Err(e)=self.verify_point_visual(&pin){return self.pointer_failure(e,Some(pt))}
                if cmd.get("x").is_some()||cmd.get("y").is_some(){if let Err(e)=self.do_move_with_speed(pt.0,pt.1,None){return self.pointer_failure(e,Some(pt));}}
                let btn=match ctype{"right_click"=>"right","middle_click"=>"middle",_=>cmd.get("button").and_then(|v|v.as_str()).unwrap_or("left")};
                if !matches!(btn,"left"|"right"|"middle"){return self.pointer_failure(PointerFault::Failed("invalid_button"),Some(pt))}
                let count=if ctype=="double_click"{2}else{cmd.get("count").and_then(|v|v.as_u64()).unwrap_or(1).clamp(1,5) as u32};
                let mod_vks:Vec<u16>=extract_str_list(cmd.get("modifiers")).iter().filter_map(|m|map_vk(m)).collect();
                let mut own_mods=Vec::new();
                let mut result=Ok(());
                for &vk in &mod_vks{
                    if self.is_interrupted(){result=Err(PointerFault::Cancelled);break}
                    if self.held_keys.contains(&vk){continue}
                    if !self.begin_key(vk){result=Err(if self.is_interrupted(){PointerFault::Cancelled}else{PointerFault::Failed("modifier_input_rejected")});break}
                    own_mods.push(vk);
                }
                if result.is_ok(){result=self.do_click(btn,count,&pin);}
                for vk in own_mods.into_iter().rev(){if !self.release_key(vk){result=Err(PointerFault::Partial("modifier_release_failed"));}}
                if result.is_ok() && btn=="left" && count==1 && cmd.get("modifiers").is_none(){
                    if let Some(spec)=cmd.get("search_edit"){return self.search_edit(spec,Some(pin.screen))}
                }
                if result.is_ok() && self.interactive_mode && !self.dry_run && self.target_hwnd.is_none() {
                    ui::overlay::overlay().trigger_click_ripple(pin.screen.0, pin.screen.1, btn);
                }
                match result{Ok(())=>ExecOutcome::ok(format!("click({}x{}@{},{})",btn,count,self.cur_x,self.cur_y)),Err(e)=>self.pointer_failure(e,Some(pt))}
            }
            "drag" => {
                let btn=cmd.get("button").and_then(|v|v.as_str()).unwrap_or("left");
                if !matches!(btn,"left"|"right"|"middle"){return self.pointer_failure(PointerFault::Failed("invalid_button"),None)}
                let speed=read_f64_any(cmd,&["speed","rate"]).filter(|&s|s>=1.0);
                let has_coord_spec=["path","points","from","to","x","y"].iter().any(|k|cmd.get(k).is_some());
                let path=self.resolve_drag_points(cmd);
                if path.len()>=2{
                    let last=*path.last().unwrap();
                    return match self.do_drag(&path,btn,speed){
                        Ok(())=>ExecOutcome::ok(format!("drag({:?}->({},{}))",path[0],last.0,last.1)),
                        Err(e)=>self.pointer_failure(e,Some(last)),
                    }
                }
                if has_coord_spec{return ExecOutcome::failed("drag requires at least 2 valid waypoints".into(),"invalid_drag_path")}
                if !self.held_buttons.contains(btn){
                    let pt=(self.cur_x,self.cur_y);let pin=match self.commit_pin(pt){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,Some(pt))};
                    if let Err(e)=self.begin_mouse(btn,&pin){return self.pointer_failure(e,Some(pt))}
                }
                ExecOutcome::ok(format!("drag_hold({})",btn))
            }
            "scroll" => {
                if !self.dry_run&&self.target_hwnd.is_none(){ui::restore_external_foreground();}
                let specified=cmd.get("x").is_some()||cmd.get("y").is_some();
                let pt=if specified{match self.checked_xy(cmd){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,None)}}
                    else if self.cur_y<46||self.cur_y>self.frame_h-46{(self.frame_w/2,self.frame_h/2)}
                    else{(self.cur_x,self.cur_y)};
                let pin=match self.commit_pin(pt){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,Some(pt))};
                if let Err(e)=self.verify_point_visual(&pin){return self.pointer_failure(e,Some(pt))}
                if specified||pt!=(self.cur_x,self.cur_y){if let Err(e)=self.do_move_with_speed(pt.0,pt.1,None){return self.pointer_failure(e,Some(pt));}}
                let dx=read_i32_any(cmd,&["dx","delta_x","scroll_x"]).unwrap_or(0).clamp(-32768,32767);
                let dy=read_i32_any(cmd,&["dy","delta_y","scroll_y"]).unwrap_or(0).clamp(-32768,32767);
                match self.do_scroll(dx,dy,&pin){Ok(())=>ExecOutcome::ok(format!("scroll(dx={},dy={}@{},{})",dx,dy,self.cur_x,self.cur_y)),Err(e)=>self.pointer_failure(e,Some(pt))}
            }
            "text" | "type" => {
                if cmd["text"].as_str().is_none_or(|s|s.is_empty()||s.chars().any(char::is_control)){
                    return ExecOutcome::failed("invalid literal text".into(),"invalid_text")
                }
                if !self.held_keys.is_empty(){return ExecOutcome::failed("release keys first".into(),"held_keys")}
                if !self.dry_run && self.target_hwnd.is_none() && self.frame_authority.is_none() {
                    ui::restore_external_foreground();
                }
                let txt = cmd.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(spec)=cmd.get("search_edit"){
                    if spec["value"]!=cmd["text"]{return self.pointer_failure(PointerFault::Failed("invalid_text"),None)}
                    return self.search_edit(spec,None)
                }
                if !self.do_text(txt){return self.pointer_failure(PointerFault::Partial("text_incomplete_or_rejected"),None)}
                let preview = txt.chars().count();
                ExecOutcome::ok(format!("text({:?})", preview))
            }
            "press" | "key" => {
                if !self.dry_run && self.target_hwnd.is_none() && self.frame_authority.is_none() {
                    ui::restore_external_foreground();
                }
                if let Some(keys) = cmd.get("keys").and_then(|v| v.as_array()) {
                    let list: Vec<String> = keys
                        .iter()
                        .filter_map(|k| k.as_str().map(|s| s.to_string()))
                        .collect();
                    if !self.do_hotkey(&list) {
                        return self.pointer_failure(PointerFault::Partial("hotkey_incomplete_or_rejected"),None);
                    }
                    return ExecOutcome::ok(format!("hotkey({:?})", list));
                }
                let key = cmd
                    .get("key")
                    .or_else(|| cmd.get("character"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mods = extract_str_list(cmd.get("modifiers"));
                let ok = if mods.is_empty() {
                    // If Ctrl is held via stateful `hold ctrl`, ensure browser focus for tab chords!
                    if !self.dry_run && self.target_hwnd.is_none() && self.frame_authority.is_none() && self.held_keys.contains(&0x11)
                    {
                        ensure_browser_focused_for_tab_chord(&["ctrl".to_string(), key.to_string()]);
                    }
                    self.do_press_key(key)
                } else {
                    let mut combo = mods;
                    combo.push(key.to_string());
                    self.do_hotkey(&combo)
                };
                if !ok {
                    return self.pointer_failure(PointerFault::Partial("key_incomplete_or_rejected"),None);
                }
                ExecOutcome::ok(format!("press({})", key))
            }
            "hotkey" | "keys" => {
                if !self.dry_run && self.target_hwnd.is_none() && self.frame_authority.is_none() {
                    ui::restore_external_foreground();
                }
                let list = extract_str_list(cmd.get("keys"));
                if !self.do_hotkey(&list) {
                    return self.pointer_failure(PointerFault::Partial("hotkey_incomplete_or_rejected"),None);
                }
                ExecOutcome::ok(format!("hotkey({:?})", list))
            }
            "hold" => {
                if !self.dry_run && self.target_hwnd.is_none() && self.frame_authority.is_none() {
                    ui::restore_external_foreground();
                }
                let explicit_ms = read_i32_any(cmd, &["ms", "duration_ms"]);

                if let Some(keys) = cmd.get("keys").and_then(|v| v.as_array()) {
                    let names: Vec<String> = keys
                        .iter()
                        .filter_map(|k| k.as_str().map(|s| s.to_string()))
                        .collect();
                    let vks: Vec<u16> = names.iter().filter_map(|k| map_vk(k)).collect();
                    for &vk in &vks {
                        if !self.begin_key(vk){return self.pointer_failure(if self.is_interrupted(){PointerFault::Cancelled}else{PointerFault::Partial("key_hold_failed")},None)}
                    }
                    if let Some(ms_raw) = explicit_ms {
                        let ms = ms_raw.clamp(20, 5000) as u64;
                        self.cancellable_sleep(ms);
                        for &vk in vks.iter().rev() {
                            if !self.release_key(vk){return self.pointer_failure(PointerFault::Partial("key_release_failed"),None)}
                        }
                        if self.is_interrupted(){return self.pointer_failure(PointerFault::Partial("key_hold_cancelled_after_down"),None)}
                        return ExecOutcome::ok(format!("hold({:?} {}ms)", names, ms));
                    }
                    return ExecOutcome::ok(format!("hold({:?})", names));
                }

                if let Some(key) = cmd
                    .get("key")
                    .or_else(|| cmd.get("character"))
                    .and_then(|v| v.as_str())
                {
                    let Some(vk) = map_vk(key) else {
                        return ExecOutcome::failed(
                            format!("hold(unknown key {:?})", key),
                            "execution_failed",
                        );
                    };
                    if !self.begin_key(vk){return self.pointer_failure(if self.is_interrupted(){PointerFault::Cancelled}else{PointerFault::Failed("key_hold_failed")},None)}
                    if let Some(ms_raw) = explicit_ms {
                        let ms = ms_raw.clamp(20, 5000) as u64;
                        self.cancellable_sleep(ms);
                        if !self.release_key(vk){return self.pointer_failure(PointerFault::Partial("key_release_failed"),None)}
                        if self.is_interrupted(){return self.pointer_failure(PointerFault::Partial("key_hold_cancelled_after_down"),None)}
                        return ExecOutcome::ok(format!("hold({} {}ms)", key, ms));
                    }
                    return ExecOutcome::ok(format!("hold({})", key));
                }

                let pt=match self.checked_xy(cmd){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,None)};
                let pin=match self.commit_pin(pt){Ok(p)=>p,Err(e)=>return self.pointer_failure(e,Some(pt))};
                if let Err(e)=self.verify_point_visual(&pin){return self.pointer_failure(e,Some(pt))}
                if cmd.get("x").is_some()||cmd.get("y").is_some(){if let Err(e)=self.do_move_with_speed(pt.0,pt.1,None){return self.pointer_failure(e,Some(pt));}}
                let btn=cmd.get("button").and_then(|v|v.as_str()).unwrap_or("left");
                if !matches!(btn,"left"|"right"|"middle"){return self.pointer_failure(PointerFault::Failed("invalid_button"),Some(pt))}
                if !self.held_buttons.contains(btn){
                    if let Err(e)=self.begin_mouse(btn,&pin){return self.pointer_failure(e,Some(pt));}
                }
                if let Some(ms)=explicit_ms {
                    self.cancellable_sleep(ms.clamp(20,5000) as u64);
                    let cancelled=self.is_interrupted();
                    if !self.release_mouse(btn){return self.pointer_failure(PointerFault::Partial("button_release_failed"),Some(pt));}
                    if cancelled{return self.pointer_failure(PointerFault::Partial("cancelled_after_down"),Some(pt));}
                }
                ExecOutcome::ok(format!("hold(btn={})",btn))
            }
            "release" => {
                if let Some(key) = cmd
                    .get("key")
                    .or_else(|| cmd.get("character"))
                    .and_then(|v| v.as_str())
                {
                    if let Some(vk) = map_vk(key) {
                        if !self.release_key(vk){return self.pointer_failure(PointerFault::Partial("key_release_failed"),None)}
                    }
                    return ExecOutcome::ok(format!("release({})", key));
                }
                if let Some(btn) = cmd.get("button").and_then(|v| v.as_str()) {
                    return if self.release_mouse(btn){ExecOutcome::ok(format!("release(btn={})",btn))}else{self.pointer_failure(PointerFault::Partial("button_release_failed"),None)};
                }
                if self.release_all(){ExecOutcome::ok("release_all()".into())}else{self.pointer_failure(PointerFault::Partial("owned_release_failed"),None)}
            }
            "sleep" => {
                // Official Skydive `sleep`: bare `sleep` defaults to 32ms (`0x7a8c08`),
                // and `collapseSleep` (`0x77be47`) deducts accumulated RTT credit!
                let req_ms = read_i32_any(cmd, &["ms", "duration_ms"])
                    .unwrap_or(32)
                    .clamp(0, 4000) as u64;
                let credit = self.rtt_credit_ms.min(req_ms);
                self.rtt_credit_ms -= credit;
                let rem = req_ms - credit;
                if rem > 0 && !self.dry_run {
                    self.cancellable_sleep(rem);
                }
                ExecOutcome::ok(format!("sleep({}ms, credit={}ms)", rem, credit))
            }
            "wait" => {
                let req_ms = if let Some(ts) = cmd.get("timestamp").and_then(|v| v.as_i64()) {
                    (ts - now_ntp_ms()).clamp(0, 4000) as u64
                } else {
                    read_i32_any(cmd, &["ms", "duration_ms"])
                        .unwrap_or(120)
                        .clamp(0, 4000) as u64
                };
                if req_ms > 0 && !self.dry_run {
                    self.cancellable_sleep(req_ms);
                }
                ExecOutcome::ok(format!("wait({}ms)", req_ms))
            }
            "inspect" => {
                self.has_pending_action_baseline=false;
                let cursor=Some((self.cur_x,self.cur_y));
                let inspect_started=Instant::now();let mut exact=None;let mut budget_ms=0u64;let mut observed_fresh=false;
                let expected_scope=if self.dry_run{None}else{self.frame_authority.as_ref().and_then(|a|a.scope())};
                let report=if self.dry_run {
                    match self.frame_fence {
                        Some(ref f) if f.latest_push_seq()>0=>f.wait_after_settle_report(0,0,cursor),
                        _=>FenceSyncReport{fence_rel_ms:0,fence_seq:0,screen_mad:0.0,tile_max_mad:0.0,timed_out:false,capture_seq:0,capture_ntp_ms:0,push_ntp_ms:0,frame_size:[0,0]},
                    }
                } else if let Some(ref fence)=self.frame_fence {
                    if let Some(win)=fence.begin_inspect_window(88,220,||self.is_interrupted()){
                        budget_ms=win.budget.as_millis().min(u64::MAX as u128) as u64;
                        let mut after=win.seq0;let mut prior=None;
                        loop{
                            let r=fence.wait_inspect_frame(&win,after,cursor,||self.is_interrupted());
                            if r.timed_out||self.is_interrupted(){break prior.unwrap_or(r)}
                            observed_fresh=true;
                            if let Some(a)=&self.frame_authority{
                                let Some(scope)=expected_scope.as_ref()else{break r};
                                let metadata_deadline=win.deadline.min(Instant::now()+win.metadata_admission);
                                exact=a.lookup_post_inspect_seq(r.fence_seq,win.floor,scope,metadata_deadline,||self.is_interrupted()).filter(|f|f.capture_ntp_ms==r.capture_ntp_ms);
                                if exact.is_some()||self.is_interrupted()||Instant::now()>=win.deadline||a.scope().as_ref()!=Some(scope){break r}
                                // A genuinely newer pushed frame may become the first
                                // announced exact observation; never reuse the older
                                // frame or restart its post-action settle floor.
                                after=r.fence_seq;prior=Some(r);
                            }else{break r}
                        }
                    }else{FenceSyncReport{fence_rel_ms:-1,fence_seq:0,screen_mad:-1.0,tile_max_mad:-1.0,timed_out:true,capture_seq:0,capture_ntp_ms:0,push_ntp_ms:0,frame_size:[0,0]}}
                } else {
                    self.force_keyframe.store(true,Ordering::SeqCst);
                    FenceSyncReport{fence_rel_ms:-1,fence_seq:0,screen_mad:-1.0,tile_max_mad:-1.0,timed_out:true,capture_seq:0,capture_ntp_ms:0,push_ntp_ms:0,frame_size:[0,0]}
                };
                // A real successful announced reference is mandatory on exact-frame P1.
                // Frame delivery and independent server decoder/effect checks remain distinct.
                let exact_valid=self.frame_authority.is_none()||exact.is_some();
                let interrupted=self.is_interrupted();
                let valid= !report.timed_out&&!interrupted&&exact_valid;
                if !self.dry_run{logx::info("PROTO",&format!("Inspect observation waited_ms={} budget_ms={} fresh_push={} exact_announced={} outcome={}",inspect_started.elapsed().as_millis(),budget_ms,observed_fresh,exact.is_some(),if interrupted{"cancelled"}else if report.timed_out{"inspect_timeout"}else if !exact_valid{"post_frame_unavailable"}else{"ready"}));}
                let mut output=json!({"fence_rel_ms":report.fence_rel_ms,"fence_seq":report.fence_seq,
                        "screen_mad":report.screen_mad,"tile_max_mad":report.tile_max_mad,
                        "timed_out":report.timed_out,"capture_seq":report.capture_seq,
                        "capture_ntp_ms":report.capture_ntp_ms,"push_ntp_ms":report.push_ntp_ms,
                        "push_rel_ms":report.fence_rel_ms,"frame_size":report.frame_size,
                        "fence_valid":valid&&!self.dry_run,"simulated":self.dry_run,"decode_verified":false});
                if let Some(ref x)=exact{output["stream_epoch"]=json!(x.stream_epoch);output["rtp_timestamp"]=json!(x.rtp_timestamp);output["capture_mono_ms"]=json!(x.capture_mono_ms);output["push_mono_ms"]=json!(x.push_mono_ms);output["geometry"]=json!(x.geometry);}
                ExecOutcome {
                    status:if interrupted{"interrupted"}else if valid{"succeeded"}else{"failed"},
                    summary:format!("inspect(seq={}, rel={}ms, mad={:.2}, tile={:.2}, to={})",report.fence_seq,report.fence_rel_ms,report.screen_mad,report.tile_max_mad,report.timed_out),
                    finish:false,ui_note:None,code:if interrupted{Some("cancelled_before_commit")}else if report.timed_out{Some("inspect_timeout")}else if !exact_valid{Some("post_frame_unavailable")}else{None},
                    output:Some(output),
                }
            }
            "focus" | "activate" => {
                let target = cmd
                    .get("target")
                    .or_else(|| cmd.get("title"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if self.dry_run {
                    return ExecOutcome::ok(format!("focus({:?})", target));
                }
                if self.frame_authority.is_some(){
                    let pt=if cmd.get("x").is_some()||cmd.get("y").is_some(){match self.checked_xy(cmd){Ok((x,y))=>Some(self.frame_to_screen(x,y)),Err(e)=>return self.pointer_failure(e,None)}}else{None};
                    return self.exact_window_command(cmd,ctype,target,pt);
                }
                if focus_or_launch_target(target) {
                    ExecOutcome::ok(format!("focus({:?})", target))
                } else {
                    ExecOutcome::failed(
                        format!("focus({:?}) target not found or blocked", target),
                        "focus_failed",
                    )
                }
            }
            "maximize" | "minimize" | "restore" => {
                let target = cmd
                    .get("target")
                    .or_else(|| cmd.get("title"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if self.dry_run {
                    return ExecOutcome::ok(format!("{}({:?})", ctype, target));
                }
                let pt_hint = if cmd.get("x").is_some() || cmd.get("y").is_some() {
                    let (fx, fy) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                    Some(self.frame_to_screen(fx, fy))
                } else {
                    None
                };
                if self.frame_authority.is_some(){return self.exact_window_command(cmd,ctype,target,pt_hint);}
                if apply_idempotent_window_state(ctype, target, pt_hint) {
                    ExecOutcome::ok(format!("{}({:?})", ctype, target))
                } else {
                    ExecOutcome::failed(
                        format!("{}({:?}) target window not found", ctype, target),
                        "window_not_found",
                    )
                }
            }
            "angle" => {
                let deg = read_f64_any(cmd, &["degrees", "angle", "value"]).unwrap_or(0.0);
                if !(-360.0..=360.0).contains(&deg) {
                    return ExecOutcome::failed(
                        "Mouse angle must be between -360 and 360 degrees.".into(),
                        "invalid_angle",
                    );
                }
                ui::overlay::overlay().set_cursor_angle(deg as f32);
                ExecOutcome::ok(format!("angle({:.1})", deg))
            }
            "confirm" => {
                let ms_raw = read_i32_any(cmd, &["ms", "duration_ms"]).unwrap_or(3000);
                let ms = ms_raw.clamp(0, 30_000) as u64;
                let has_xy = cmd.get("x").is_some() || cmd.get("y").is_some();
                let target_frame_xy = if has_xy {
                    let pt = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                    if !self.dry_run && !self.custom_safety {
                        let _ = self.do_move_with_speed(pt.0, pt.1, None);
                    }
                    Some(pt)
                } else {
                    None
                };
                let target_screen_xy = target_frame_xy.map(|(fx, fy)| self.frame_to_screen(fx, fy));
                let title = cmd
                    .get("title")
                    .or_else(|| cmd.get("action"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("高危操作待确认 (Confirm Action)")
                    .to_string();
                let detail = cmd
                    .get("message")
                    .or_else(|| cmd.get("text"))
                    .or_else(|| cmd.get("action"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("模型请求在执行敏感/高危动作前暂停等待您的审核确认。")
                    .to_string();

                if self.interactive_mode && !self.dry_run {
                    if let Some(ref shared) = self.shared_state {
                        let confirm_explicit = self.custom_safety
                            || shared
                                .store
                                .lock()
                                .map(|s| s.settings().confirm_explicit)
                                .unwrap_or(false);
                        let now_u = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let rev = PendingReview {
                            id: make_review_id("confirm"),
                            source: AuditSource::ServerConfirm,
                            risk_level: if self.custom_safety {
                                RiskLevel::High
                            } else {
                                RiskLevel::Medium
                            },
                            title: title.clone(),
                            action_label: title.clone(),
                            detail: detail.clone(),
                            command_preview: format!("confirm({}ms)", ms),
                            target_frame_xy,
                            target_screen_xy,
                            countdown_ms: if ms > 0 { Some(ms) } else { None },
                            require_explicit: confirm_explicit,
                            allow_label: "放行继续 (Tab)".to_string(),
                            deny_label: "拦截取消 (Esc)".to_string(),
                            alternative_label: None,
                            created_unix: now_u,
                        };
                        let wait_cap = if confirm_explicit {
                            Duration::from_secs(60)
                        } else {
                            Duration::from_millis(ms.max(500) + 1500)
                        };
                        let dec = shared
                            .reviews
                            .request_blocking(rev, wait_cap, || self.is_interrupted());
                        if !dec.is_allow() {
                            return ExecOutcome {
                                status: if self.custom_safety { "failed" } else { "interrupted" },
                                summary: format!("confirm_cancelled({:?})", dec),
                                finish: false,
                                ui_note: Some(format!("🛡️ 已取消高危确认：{}", title)),
                                code: Some(if self.custom_safety {
                                    "confirmation_not_approved"
                                } else {
                                    "review_cancelled"
                                }),
                                output: Some(json!({
                                    "review": dec.review_wire_value(),
                                    "not_executed": true
                                })),
                            };
                        }
                        return ExecOutcome {
                            status: "succeeded",
                            summary: format!("confirm({:?}, {})", title, dec.review_wire_value()),
                            finish: false,
                            ui_note: Some(format!("✓ {} · {}", title, dec.label_zh())),
                            code: None,
                            output: Some(json!({ "review": dec.review_wire_value() })),
                        };
                    }
                }

                if self.custom_safety {
                    return ExecOutcome {
                        status: "failed",
                        summary: "explicit confirmation required; no approval received".into(),
                        finish: false,
                        ui_note: Some("本动作需要你明确确认，当前未执行。你仍可继续提出新的合法任务。".into()),
                        code: Some("confirmation_not_approved"),
                        output: Some(json!({"review":"not_supported","not_executed":true})),
                    };
                }
                let sleep_ms = ms.min(4000);
                if sleep_ms > 0 && !self.dry_run {
                    self.cancellable_sleep(sleep_ms);
                }
                ExecOutcome {
                    status: "succeeded",
                    summary: format!("confirm({:?})", title),
                    finish: false,
                    ui_note: Some(title),
                    code: None,
                    output: Some(json!({ "review": "elapsed" })),
                }
            }
            "confirm.cancel" => {
                if let Some(ref shared) = self.shared_state {
                    shared.reviews.cancel_all("confirm_cancel");
                }
                ui::overlay::overlay().set_confirm_ring(None);
                ExecOutcome::ok("confirm.cancel".to_string())
            }
            "task.activate" => {
                let tid = cmd.get("task_id").or_else(|| cmd.get("id")).and_then(|v| v.as_str());
                let title = cmd.get("title").or_else(|| cmd.get("label")).and_then(|v| v.as_str());
                let out = if let Some(ref shared) = self.shared_state {
                    let rec = shared.vfs.lock().unwrap().activate_task(tid, title);
                    Some(json!({ "task_id": rec.id, "title": rec.title, "state": rec.state }))
                } else {
                    None
                };
                ExecOutcome {
                    status: "succeeded",
                    summary: format!("task.activate({:?})", title.or(tid).unwrap_or("")),
                    finish: false,
                    ui_note: title.map(|s| s.to_string()),
                    code: None,
                    output: out,
                }
            }
            "task.dismiss" => {
                let tid = cmd.get("task_id").or_else(|| cmd.get("id")).and_then(|v| v.as_str());
                if let Some(ref shared) = self.shared_state {
                    let _ = shared.vfs.lock().unwrap().dismiss_task(tid);
                }
                ExecOutcome::ok("task.dismiss()".to_string())
            }
            "stop" | "hangup" | "task.finish" | "done" => {
                self.has_pending_action_baseline = false;
                if let Some(ref shared) = self.shared_state {
                    let tid = cmd.get("task_id").and_then(|v| v.as_str());
                    shared.vfs.lock().unwrap().finish_active_task(tid);
                }
                if !self.release_all(){return self.pointer_failure(PointerFault::Partial("owned_release_failed"),None)}
                ExecOutcome {
                    status: "succeeded",
                    summary: format!("finish({})", ctype),
                    finish: true,
                    ui_note: Some("Done".to_string()),
                    code: None,
                    output: None,
                }
            }
            "canvas.list" => ExecOutcome {
                status: "succeeded",
                summary: "canvas.list()".to_string(),
                finish: false,
                ui_note: None,
                code: None,
                output: Some(ui::canvas::canvas_manager().list_json()),
            },
            "canvas" => {
                let out = if !self.dry_run {
                    Some(ui::canvas::canvas_manager().apply_canvas_command(cmd))
                } else {
                    Some(json!({ "simulated": true }))
                };
                ExecOutcome {
                    status: "succeeded",
                    summary: "canvas()".to_string(),
                    finish: false,
                    ui_note: cmd.get("title").and_then(|v| v.as_str()).map(|s| format!("Canvas: {}", s)),
                    code: None,
                    output: out,
                }
            }
            "annotations.clear" => {
                if !self.dry_run {
                    ui::overlay::overlay().clear_annotations();
                }
                ExecOutcome {
                    status: "succeeded",
                    summary: "annotations.clear()".to_string(),
                    finish: false,
                    ui_note: Some(String::new()),
                    code: None,
                    output: None,
                }
            }
            "ink" | "label" | "box" | "rect" | "line" | "platter" | "circle" | "arc"
            | "polyline" | "fill" => {
                let tool = cmd.get("tool").and_then(|v| v.as_str()).unwrap_or("");
                if !self.dry_run {
                    let _ = ui::overlay::overlay().apply_command(
                        cmd,
                        None,
                        self.frame_w,
                        self.frame_h,
                        self.screen_origin_x,
                        self.screen_origin_y,
                        self.screen_w,
                        self.screen_h,
                    );
                }
                if tool == "eraser" || tool == "erase" {
                    return ExecOutcome {
                        status: "succeeded",
                        summary: "ink(eraser)".to_string(),
                        finish: false,
                        ui_note: Some(String::new()),
                        code: None,
                        output: None,
                    };
                }
                let note = cmd
                    .get("text")
                    .or_else(|| cmd.get("title"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().to_string());
                ExecOutcome {
                    status: "succeeded",
                    summary: match &note {
                        Some(t) => {
                            format!("{}({:?})", ctype, t.chars().take(48).collect::<String>())
                        }
                        None => format!("{}()", ctype),
                    },
                    finish: false,
                    ui_note: note,
                    code: None,
                    output: None,
                }
            }
            t if t.starts_with("vfs.") || t.starts_with("notes.") => {
                if let Some(ref shared) = self.shared_state {
                    match shared.vfs.lock().unwrap().execute_tool_call(t, cmd) {
                        Ok(out) => ExecOutcome {
                            status: "succeeded",
                            summary: format!("{}()", t),
                            finish: false,
                            ui_note: None,
                            code: None,
                            output: Some(out),
                        },
                        Err(e) => ExecOutcome::failed(e, "vfs_error"),
                    }
                } else {
                    ExecOutcome::failed("VFS unavailable".into(), "vfs_unavailable")
                }
            }
            _ => ExecOutcome {
                status: "skipped",
                summary: format!("unsupported({})", raw_type),
                finish: false,
                ui_note: None,
                code: None,
                output: None,
            },
        }
    }

    pub fn release_all(&mut self)->bool {
        let mut ok=true;
        let keys:Vec<u16>=self.held_keys.iter().copied().collect();
        for vk in keys{if !self.release_key(vk){ok=false;}}
        let btns:Vec<String>=self.held_buttons.iter().cloned().collect();
        for b in btns{if !self.release_mouse(&b){ok=false;}}
        ok
    }

    fn cancellable_sleep(&self, ms: u64) {
        let mut rem = ms;
        while rem > 0 && !self.is_interrupted() {
            let slice = rem.min(16);
            std::thread::sleep(Duration::from_millis(slice));
            rem -= slice;
        }
    }

    fn checked_xy(&self,cmd:&Value)->Result<(i32,i32),PointerFault>{
        fn axis(v:Option<&Value>,cur:i32,frame:i32,screen:i32)->Option<i32>{
            if let Some(v)=v{
                match v{
                    Value::Number(n)=>{if !n.as_f64()?.is_finite(){return None}},
                    Value::Object(m) if m.len()==1 && (m.contains_key("absolute")||m.contains_key("relative")) =>{
                        if !m.values().next()?.as_f64()?.is_finite(){return None}
                    },
                    _=>return None,
                }
            }
            let n=resolve_coord_scaled(v,cur,frame,screen);(n>=0&&n<frame).then_some(n)
        }
        Ok((axis(cmd.get("x"),self.cur_x,self.frame_w,self.screen_w).ok_or(PointerFault::Failed("invalid_frame_coordinate"))?,
            axis(cmd.get("y"),self.cur_y,self.frame_h,self.screen_h).ok_or(PointerFault::Failed("invalid_frame_coordinate"))?))
    }
    fn pointer_failure(&mut self,e:PointerFault,point:Option<(i32,i32)>)->ExecOutcome{
        let (status,code,reason,uncertain)=match e{
            PointerFault::Cancelled=>("interrupted","cancelled_before_commit","cancelled_before_commit",false),
            PointerFault::Takeover=>("interrupted","user_takeover","human_mouse_takeover",false),
            PointerFault::Failed(r)=>("failed",r,r,false),
            PointerFault::Partial(r)=>("interrupted","commit_uncertain",r,true),
        };
        self.has_pending_action_baseline=false;
        ExecOutcome{status,summary:format!("pointer {} ({},{})",reason,self.cur_x,self.cur_y),finish:false,
            ui_note:None,code:Some(code),output:Some(json!({"reason":reason,"motion_outcome":if status=="failed"{"Failed"}else if code=="user_takeover"{"Takeover"}else{"Cancelled"},
                "requested_frame":point,"actual_frame":[self.cur_x,self.cur_y],"commit_uncertain":uncertain,"not_executed":!uncertain}))}
    }
    fn target_pin(&self,pt:(i32,i32),commit:bool)->Result<PointerPin,PointerFault>{
        if self.is_interrupted(){return Err(PointerFault::Cancelled)}
        if !self.exact_geometry_ok(){return Err(PointerFault::Failed("observation_geometry_changed"))}
        pointer_guard::pin(pt,(self.frame_w,self.frame_h),(self.screen_origin_x,self.screen_origin_y),(self.screen_w,self.screen_h),self.initial_target.as_ref(),self.target_hwnd.is_some(),self.dry_run,commit)
            .ok_or(PointerFault::Failed(if commit{"target_changed_or_unavailable"}else{"pointer_not_reached"}))
    }
    fn commit_pin(&self,pt:(i32,i32))->Result<PointerPin,PointerFault>{self.target_pin(pt,true)}
    fn actual_point_ok(&self,pin:&PointerPin)->bool{
        if(self.cur_x,self.cur_y)!=pin.frame{return false}
        if self.dry_run||pin.targeted{return true}
        let mut pos=win32::POINT::default();unsafe{win32::GetCursorPos(&mut pos)!=0&&(pos.x-pin.screen.0).abs()<=2&&(pos.y-pin.screen.1).abs()<=2}
    }
    fn sync_actual_frame(&mut self){
        if self.dry_run||self.target_hwnd.is_some(){return}
        let mut q=win32::POINT::default();
        if unsafe{win32::GetCursorPos(&mut q)}!=0{
            self.cur_x=(((q.x-self.screen_origin_x) as f64/self.screen_w as f64)*self.frame_w as f64).round() as i32;
            self.cur_y=(((q.y-self.screen_origin_y) as f64/self.screen_h as f64)*self.frame_h as f64).round() as i32;
            self.cur_x=self.cur_x.clamp(0,self.frame_w-1);self.cur_y=self.cur_y.clamp(0,self.frame_h-1);
        }
    }
    fn verify_commit(&mut self,pin:&PointerPin)->MoveResult{
        if self.is_interrupted(){return Err(PointerFault::Cancelled)}
        if self.check_human_mouse_takeover().is_some(){return Err(PointerFault::Takeover)}
        if !self.actual_point_ok(pin){self.sync_actual_frame();return Err(PointerFault::Failed("pointer_not_reached"))}
        #[cfg(test)] if self.dry_run&&self.hooks.target_changed{return Err(PointerFault::Failed("target_changed_or_unavailable"));}
        let current=self.commit_pin(pin.frame)?;
        if current!=*pin{return Err(PointerFault::Failed("target_changed_or_unavailable"))}
        Ok(())
    }

    fn resolve_xy(&self, cmd: &Value, def_x: i32, def_y: i32) -> (i32, i32) {
        let nx = resolve_coord_scaled(cmd.get("x"), def_x, self.frame_w, self.screen_w);
        let ny = resolve_coord_scaled(cmd.get("y"), def_y, self.frame_h, self.screen_h);
        (nx.clamp(0, self.frame_w - 1), ny.clamp(0, self.frame_h - 1))
    }

    fn resolve_drag_points(&self,cmd:&Value)->Vec<(i32,i32)>{
        fn axis(v:&Value,current:i32,frame:i32,screen:i32)->Option<i32>{
            match v{
                Value::Number(n)=>{if !n.as_f64()?.is_finite(){return None}},
                Value::Object(m) if m.len()==1&&(m.contains_key("absolute")||m.contains_key("relative"))=>{if !m.values().next()?.as_f64()?.is_finite(){return None}},
                _=>return None
            }
            let x=resolve_coord_scaled(Some(v),current,frame,screen);(0<=x&&x<frame).then_some(x)
        }
        let point=|v:&Value,cur:(i32,i32)|->Option<(i32,i32)>{
            let parse_str=|t:&str,c:i32,f:i32,s:i32|->Option<i32>{
                let q=t.trim();let n=q.parse::<f64>().ok()?;if !n.is_finite(){return None}
                let x=if q.starts_with('+')||q.starts_with('-'){c+(n*f as f64/s.max(1) as f64).round() as i32}else{n.round() as i32};
                (0<=x&&x<f).then_some(x)
            };
            if let Some(t)=v.as_str(){
                let a:Vec<_>=t.split(',').collect();if a.len()!=2{return None}
                Some((parse_str(a[0],cur.0,self.frame_w,self.screen_w)?,parse_str(a[1],cur.1,self.frame_h,self.screen_h)?))
            }else if let Some(a)=v.as_array(){
                if a.len()!=2{return None}Some((axis(&a[0],cur.0,self.frame_w,self.screen_w)?,axis(&a[1],cur.1,self.frame_h,self.screen_h)?))
            }else if let Some(m)=v.as_object(){
                Some((if let Some(x)=m.get("x"){axis(x,cur.0,self.frame_w,self.screen_w)?}else{cur.0},if let Some(y)=m.get("y"){axis(y,cur.1,self.frame_h,self.screen_h)?}else{cur.1}))
            }else{None}
        };
        let mut pts=Vec::new();let mut cur=(self.cur_x,self.cur_y);
        if let Some(path)=cmd.get("path").or_else(||cmd.get("points")){
            let Some(arr)=path.as_array()else{return vec![]};
            if arr.len()<2||arr.len()>512{return vec![]}
            for p in arr{let Some(q)=point(p,cur)else{return vec![]};pts.push(q);cur=q;}
        }else if cmd.get("from").is_some()||cmd.get("to").is_some(){
            let Some(a)=cmd.get("from").and_then(|v|point(v,cur))else{return vec![]};
            let Some(b)=cmd.get("to").and_then(|v|point(v,a))else{return vec![]};pts.extend([a,b]);
        }else if cmd.get("x").is_some()||cmd.get("y").is_some(){
            let Ok(b)=self.checked_xy(cmd)else{return vec![]};pts.extend([cur,b]);
        }
        pts
    }

    /// Official `Skydive.exe` (`DesktopPointer.swift` `0x71eb00..0x720201`) 125 Hz (`8 ms`) dual-curve motion:
    /// - Free move (`!is_dragging`): critically-damped spring (`omega=7`) + Fitts logarithmic duration (`5200 pt/s`).
    /// - Drag move (`is_dragging`): cubic Hermite smoothstep (`3t^2 - 2t^3`) + linear duration (`dist / rate`),
    ///   NEVER skipping interpolation even when `speed > 5200` so games & canvases receive full `WM_MOUSEMOVE` paths!
    fn do_move_with_speed(&mut self,fx:i32,fy:i32,explicit_speed:Option<f64>)->MoveResult{
        if self.is_interrupted(){return Err(PointerFault::Cancelled)}
        if self.check_human_mouse_takeover().is_some(){return Err(PointerFault::Takeover)}
        let(nx,ny)=(fx,fy);
        if nx<0||nx>=self.frame_w||ny<0||ny>=self.frame_h{return Err(PointerFault::Failed("invalid_frame_coordinate"))}
        if self.dry_run||self.target_hwnd.is_some(){return self.do_move_instant(nx,ny)}
        // Start from the actual OS cursor, not a remembered pre-idle point.
        self.sync_actual_frame();
        let(x0,y0)=(self.cur_x,self.cur_y);let(sx0,sy0)=self.frame_to_screen(x0,y0);let(sx1,sy1)=self.frame_to_screen(nx,ny);
        let dist_px=((sx1-sx0) as f64).hypot((sy1-sy0) as f64);
        if dist_px<2.0{return self.do_move_instant(nx,ny)}
        let is_dragging=!self.held_buttons.is_empty();
        let dur_sec=match explicit_speed{
            Some(spd) if !is_dragging&&spd>BALANCED_RATE_PT_PER_S=>0.0,
            Some(spd)=>(dist_px/spd.max(1.0)).clamp(0.016,1.20),
            None if is_dragging=>(dist_px/BALANCED_RATE_PT_PER_S).clamp(0.024,0.80),
            None=>{let d_eff=600.0*(1.0+dist_px/100.0).ln()/LN_7;(d_eff/BALANCED_RATE_PT_PER_S).clamp(0.016,0.20)}
        };
        if dur_sec>=0.012{
            let steps=((dur_sec/0.008).ceil() as i32).clamp(2,120);
            for s in 1..steps{
                if self.is_interrupted(){return Err(PointerFault::Cancelled)}
                if self.check_human_mouse_takeover().is_some(){return Err(PointerFault::Takeover)}
                let t=s as f64/steps as f64;
                let ease=if is_dragging{t*t*(3.0-2.0*t)}else{(1.0-(1.0+7.0*t)*(-7.0*t).exp())/SPRING_NORM};
                let ix=(x0 as f64+(nx-x0) as f64*ease).round() as i32;let iy=(y0 as f64+(ny-y0) as f64*ease).round() as i32;
                self.do_move_instant(ix,iy)?;
                #[cfg(not(test))]std::thread::sleep(Duration::from_millis(8));
            }
        }
        self.do_move_instant(nx,ny)?;
        #[cfg(not(test))]std::thread::sleep(Duration::from_millis(12));
        if self.is_interrupted(){return Err(PointerFault::Cancelled)}
        if self.check_human_mouse_takeover().is_some(){return Err(PointerFault::Takeover)}
        let p=self.target_pin((nx,ny),false)?;
        if !self.actual_point_ok(&p){self.sync_actual_frame();return Err(PointerFault::Failed("pointer_not_reached"))}
        Ok(())
    }

    fn do_move_instant(&mut self,fx:i32,fy:i32)->MoveResult{
        let gate=self.commit_gate.clone();let _guard=gate.lock().map_err(|_|PointerFault::Failed("commit_gate_failed"))?;
        let pin=self.target_pin((fx,fy),false)?;
        if self.is_interrupted(){return Err(PointerFault::Cancelled)}
        if self.dry_run{
            #[cfg(test)] {if self.hooks.fail_move{return Err(PointerFault::Failed("pointer_not_reached"))}self.hooks.moves+=1;self.hooks.trace.borrow_mut().push("move");}
            self.cur_x=fx;self.cur_y=fy;
            #[cfg(test)] if self.hooks.cancel_after_movecount==Some(self.hooks.moves){self.cancel_flag.store(true,Ordering::SeqCst);}
            return Ok(())
        }
        if pin.targeted{
            let h=pin.child.as_ref().ok_or(PointerFault::Failed("target_changed_or_unavailable"))?.hwnd();
            let(lx,ly)=pin.local;let lp=(((ly&0xffff)<<16)|(lx&0xffff)) as win32::LPARAM;
            if unsafe{win32::PostMessageW(h,win32::WM_MOUSEMOVE,0,lp)}==0{return Err(PointerFault::Failed("pointer_input_rejected"))}
            self.mark_delivery();self.cur_x=fx;self.cur_y=fy;return Ok(())
        }
        let (sx, sy) = pin.screen;
        let mut reject_stage = "";
        let mut reject_err = 0i32;
        let ok = unsafe {
            if win32::SetCursorPos(sx, sy) == 0 {
                reject_stage = "SetCursorPos";
                reject_err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                false
            } else {
                let vx = win32::GetSystemMetrics(win32::SM_XVIRTUALSCREEN);
                let vy = win32::GetSystemMetrics(win32::SM_YVIRTUALSCREEN);
                let vw = win32::GetSystemMetrics(win32::SM_CXVIRTUALSCREEN);
                let vh = win32::GetSystemMetrics(win32::SM_CYVIRTUALSCREEN);
                if vw <= 1 || vh <= 1 {
                    reject_stage = "VirtualScreen";
                    false
                } else {
                    let ax = (((sx - vx) as i64 * 65535) / (vw - 1) as i64).clamp(0, 65535) as i32;
                    let ay = (((sy - vy) as i64 * 65535) / (vh - 1) as i64).clamp(0, 65535) as i32;
                    let ok_si = send_inputs(&[win32::INPUT {
                        r#type: win32::INPUT_MOUSE,
                        u: win32::INPUT_UNION {
                            mi: win32::MOUSEINPUT {
                                dx: ax,
                                dy: ay,
                                mouseData: 0,
                                dwFlags: win32::MOUSEEVENTF_MOVE
                                    | win32::MOUSEEVENTF_ABSOLUTE
                                    | win32::MOUSEEVENTF_VIRTUALDESK,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    }]);
                    if !ok_si {
                        reject_stage = "SendInput";
                        reject_err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    }
                    ok_si
                }
            }
        };
        if !ok {
            logx::warn(
                "CMD",
                &format!(
                    "pointer_input_rejected stage={} win32_err={} target_screen=({},{})",
                    reject_stage, reject_err, sx, sy
                ),
            );
            self.sync_actual_frame();
            return Err(PointerFault::Failed("pointer_input_rejected"));
        }
        self.cur_x=fx;self.cur_y=fy;
        if !self.actual_point_ok(&pin){self.sync_actual_frame();return Err(PointerFault::Failed("pointer_not_reached"))}
        self.mark_delivery();self.last_injected_screen_pos=Some((sx,sy,std::time::Instant::now()));Ok(())
    }

    fn do_click(&mut self,button:&str,count:u32,pin:&PointerPin)->MoveResult{
        let mut committed=0;
        for _ in 0..count{
            if let Err(e)=self.begin_mouse(button,pin){return if committed>0{Err(PointerFault::Partial("partial_click_sequence"))}else{Err(e)}}
            committed+=1;
            self.cancellable_sleep(28);
            let cancelled=self.is_interrupted();
            if !self.release_mouse(button){return Err(PointerFault::Partial("button_release_failed"))}
            if cancelled{return Err(PointerFault::Partial("cancelled_after_down"))}
            self.cancellable_sleep(if committed<count{36}else{20});
            if self.is_interrupted(){return Err(PointerFault::Partial("cancelled_after_down"))}
        }
        Ok(())
    }

    // Deliberately no automatic alternate input after OS rejection. Explicit window operations remain separate.
    

    fn do_drag(&mut self,pts:&[(i32,i32)],button:&str,speed:Option<f64>)->MoveResult{
        let first=pts[0];let pin=self.commit_pin(first)?;
        self.verify_point_visual(&pin)?;
        self.do_move_with_speed(first.0,first.1,None)?;
        if !self.dry_run&&self.target_hwnd.is_none()&&self.frame_authority.is_none(){
            let(sx,sy)=self.frame_to_screen(first.0,first.1);
            if self.is_interrupted(){return Err(PointerFault::Cancelled)}
            ensure_point_window_focused(sx,sy);
        }
        self.begin_mouse(button,&pin)?;
        self.cancellable_sleep(16);
        let mut result=Ok(());
        let speed=Some(speed.unwrap_or(DEFAULT_GAME_DRAG_SPEED_PT_PER_S));
        for &(x,y) in &pts[1..]{
            if self.is_interrupted(){result=Err(PointerFault::Partial("drag_cancelled_after_down"));break}
            if self.do_move_with_speed(x,y,speed).is_err(){result=Err(PointerFault::Partial("drag_path_incomplete"));break}
        }
        self.cancellable_sleep(16);
        if self.is_interrupted(){result=Err(PointerFault::Partial("drag_cancelled_after_down"))}
        if !self.release_mouse(button){return Err(PointerFault::Partial("button_release_failed"))}
        result
    }

    fn do_scroll(&mut self,dx:i32,dy:i32,pin:&PointerPin)->MoveResult{
        let mut sent=0;
        if dx!=0||dy!=0{self.verify_point_visual(pin)?;}
        for(total,flag,msg) in [(dy,win32::MOUSEEVENTF_WHEEL,0x020Au32),(dx,win32::MOUSEEVENTF_HWHEEL,0x020Eu32)]{
            let mut rem=total;let chunk=(total.abs()/6).max(120);
            while rem!=0{
                let step=if pin.targeted{rem}else if rem.abs()>chunk{chunk*rem.signum()}else{rem};
                let gate=self.commit_gate.clone();let guard=gate.lock().map_err(|_|PointerFault::Failed("commit_gate_failed"))?;
                if let Err(e)=self.verify_commit(pin){return if sent>0{Err(PointerFault::Partial("partial_scroll"))}else{Err(e)}}
                let ok=if self.dry_run{
                    #[cfg(test)]{self.hooks.trace.borrow_mut().push("scroll");if self.hooks.scroll_cancel_after_first{self.cancel_flag.store(true,Ordering::SeqCst);}}
                    true
                }else if pin.targeted{
                    let h=pin.child.as_ref().ok_or(PointerFault::Failed("target_changed_or_unavailable"))?.hwnd();
                    // WM_MOUSEWHEEL/WM_MOUSEHWHEEL lParam is screen coordinates.
                    let(sx,sy)=pin.screen;let lp=(((sy&0xffff)<<16)|(sx&0xffff)) as win32::LPARAM;
                    let wp=(((step as i16 as u16) as usize)<<16) as win32::WPARAM;
                    unsafe{win32::PostMessageW(h,msg,wp,lp)!=0}
                }else{send_inputs(&[win32::INPUT{r#type:win32::INPUT_MOUSE,u:win32::INPUT_UNION{mi:win32::MOUSEINPUT{dx:0,dy:0,mouseData:step as win32::DWORD,dwFlags:flag,time:0,dwExtraInfo:0}}}])};
                drop(guard);
                if !ok{return if sent>0{Err(PointerFault::Partial("partial_scroll"))}else{Err(PointerFault::Failed("input_rejected"))}}
                self.mark_delivery();sent+=1;rem-=step;
                if rem!=0{self.cancellable_sleep(6);}
            }
        }
        if self.is_interrupted(){return if sent>0{Err(PointerFault::Partial("scroll_cancelled_after_commit"))}else{Err(PointerFault::Cancelled)}}
        Ok(())
    }

    fn mouse_packet(&self,button:&str,down:bool,hwnd:Option<win32::HWND>,local:(i32,i32))->bool{
        if self.dry_run{
            #[cfg(test)] {
                self.hooks.trace.borrow_mut().push(if down{"down"}else{"up"});
                if down&&self.hooks.cancel_after_down{self.cancel_flag.store(true,Ordering::SeqCst);}
                if !down&&self.hooks.cancel_after_up{self.cancel_flag.store(true,Ordering::SeqCst);}
                if !down&&self.hooks.fail_up{return false}
            }
            return true
        }
        if let Some(h)=hwnd{
            let(lx,ly)=local;let lp=(((ly&0xffff)<<16)|(lx&0xffff)) as win32::LPARAM;
            let(msg,wp)=match(button,down){("right",true)=>(win32::WM_RBUTTONDOWN,2usize),("right",false)=>(win32::WM_RBUTTONUP,0usize),("middle",true)=>(0x0207,16usize),("middle",false)=>(0x0208,0usize),(_,true)=>(win32::WM_LBUTTONDOWN,1usize),(_,false)=>(win32::WM_LBUTTONUP,0usize)};
            return unsafe{win32::PostMessageW(h,msg,wp,lp)!=0}
        }
        let flag=match(button,down){("right",true)=>win32::MOUSEEVENTF_RIGHTDOWN,("right",false)=>win32::MOUSEEVENTF_RIGHTUP,("middle",true)=>win32::MOUSEEVENTF_MIDDLEDOWN,("middle",false)=>win32::MOUSEEVENTF_MIDDLEUP,(_,true)=>win32::MOUSEEVENTF_LEFTDOWN,(_,false)=>win32::MOUSEEVENTF_LEFTUP};
        send_inputs(&[win32::INPUT{r#type:win32::INPUT_MOUSE,u:win32::INPUT_UNION{mi:win32::MOUSEINPUT{dx:0,dy:0,mouseData:0,dwFlags:flag,time:0,dwExtraInfo:0}}}])
    }
    fn begin_mouse(&mut self,button:&str,pin:&PointerPin)->MoveResult{
        if self.held_buttons.contains(button){return Err(PointerFault::Partial("button_already_owned"))}
        if !self.pointer_visual_committed{self.verify_point_visual(pin)?;}
        let gate=self.commit_gate.clone();let _guard=gate.lock().map_err(|_|PointerFault::Failed("commit_gate_failed"))?;
        self.verify_commit(pin)?;
        // Linearization: cancellation observed before this check prevents down; after this point only necessary release.
        if self.is_interrupted(){return Err(PointerFault::Cancelled)}
        let dest=if pin.targeted&&!self.dry_run{Some(pin.child.as_ref().ok_or(PointerFault::Failed("target_changed_or_unavailable"))?.hwnd())}else{None};
        if !self.mouse_packet(button,true,dest,pin.local){return Err(PointerFault::Failed("input_rejected"))}
        self.mark_delivery();self.pointer_visual_committed=true;
        self.held_buttons.insert(button.to_owned());self.held_button_pins.insert(button.to_owned(),pin.clone());
        if let Some(h)=dest{self.focused_hwnd=Some(h)}
        Ok(())
    }
    fn release_mouse(&mut self,button:&str)->bool{
        if !self.held_buttons.contains(button){return true}
        let Some(pin)=self.held_button_pins.get(button).cloned()else{return false};
        let dest=if pin.targeted&&!self.dry_run{
            // Release only the exact child that owned the down, never a different window.
            let screen=pointer_guard::screen_for((self.cur_x,self.cur_y),(self.frame_w,self.frame_h),(self.screen_origin_x,self.screen_origin_y),(self.screen_w,self.screen_h),self.initial_target.as_ref()).unwrap_or(pin.screen);
            let Some(p)=pointer_guard::pinned_release_point(&pin,screen)else{return false};(Some(p.0),p.1)
        }else{(None,pin.local)};
        if !self.mouse_packet(button,false,dest.0,dest.1){return false}
        self.held_buttons.remove(button);self.held_button_pins.remove(button);true
    }
    fn begin_key(&mut self,vk:u16)->bool{
        if self.held_keys.contains(&vk){return true}
        let pin=if !self.dry_run{
            if let Some(h)=self.focused_hwnd.or(self.target_hwnd){
                let Some(pin)=WindowStamp::sample(h)else{return false};
                let Some(root)=self.initial_target.as_ref()else{return false};
                if pin.pid!=root.pid||!pin.enabled(){return false}Some(pin)
            }else{None}
        }else{None};
        if !self.send_vk(vk,false,pin.as_ref()){return false}
        self.held_key_pins.insert(vk,pin);
        self.held_keys.insert(vk);true
    }
    fn release_key(&mut self,vk:u16)->bool{
        if !self.held_keys.contains(&vk){return true}
        let Some(pin)=self.held_key_pins.get(&vk)else{return false};
        if !self.send_vk(vk,true,pin.as_ref()){return false}
        self.held_key_pins.remove(&vk);self.held_keys.remove(&vk);true
    }

    fn search_edit(&mut self,spec:&Value,point:Option<(i32,i32)>)->ExecOutcome{
        let text=spec["value"].as_str().unwrap_or("");
        let submit=spec["mode"]=="search";
        let deny=|this:&mut Self|this.pointer_failure(if point.is_some(){PointerFault::Partial("search_focus_unverified")}else{PointerFault::Failed("search_focus_unverified")},None);
        if (!submit && spec["mode"]!="input") || self.dry_run || self.target_hwnd.is_some()
            || self.active_frame.is_none() || self.active_server_turn==0 || !self.held_keys.is_empty()
            || !self.held_buttons.is_empty() || text.trim().is_empty() || text.chars().count()>80
            || text.chars().any(char::is_control) || self.is_interrupted() {return deny(self)}
        let start=Instant::now();
        let field=loop{
            if let Some(field)=super::search_field::SearchField::editor(){break field}
            if self.is_interrupted() || start.elapsed().as_millis()>200{return deny(self)}
            self.cancellable_sleep(24);
        };
        if point.is_some_and(|p|!field.contains(p)) || self.is_interrupted(){return deny(self)}
        let original=self.active_frame.clone();
        if point.is_some() || !self.exact_foreground_ok(){
            let Some(clicked)=self.frame_authority.as_ref().zip(original.as_ref())
                .and_then(|(authority,frame)|authority.clicked_editor_frame(frame)) else{return deny(self)};
            self.active_frame=Some(clicked);
        }
        let result=(||{
        if !self.exact_foreground_ok() || !field.valid(){return deny(self)}
        let same=field.matches(text);
        if !same{
            let gate=self.commit_gate.clone();
            let Ok(_guard)=gate.lock() else{return deny(self)};
            if self.is_interrupted() || !self.exact_foreground_ok() || !field.valid(){return deny(self)}
            if !field.set(text){return self.pointer_failure(PointerFault::Partial("search_write_rejected"),None)}
            self.mark_delivery();
        }
        let check=Instant::now();
        loop{
            if self.is_interrupted() || !field.valid(){return self.pointer_failure(PointerFault::Partial("search_focus_changed"),None)}
            if field.matches(text){break}
            if check.elapsed().as_millis()>350{return self.pointer_failure(PointerFault::Partial("search_value_unverified"),None)}
            self.cancellable_sleep(25);
        }
        if submit{
            // Suggestions can move the native child focus while the UIA editor stays focused.
            if !self.exact_foreground_ok() && field.valid(){
                if let Some(next)=self.frame_authority.as_ref().zip(self.active_frame.as_ref()).and_then(|(a,r)|a.clicked_editor_frame(r)){self.active_frame=Some(next)}
            }
            if self.check_human_mouse_takeover().is_some() || !field.matches(text) || self.is_interrupted() || !self.do_press_key("enter"){
                return self.pointer_failure(PointerFault::Partial("search_submission_unverified"),None)
            }
        }
        let mut result=ExecOutcome::ok(format!("search_field verified chars={} submitted={} elapsed_ms={}",text.chars().count(),submit,start.elapsed().as_millis()));
        result.output=Some(json!({"field_value_verified":true,"submitted":submit,"already_matched":same,"edit_ms":start.elapsed().as_millis() as u64}));
        result
        })();
        self.active_frame=original;
        result
    }
    fn do_text(&mut self,text:&str)->bool{
        if text.chars().any(char::is_control)||!self.held_keys.is_empty(){return false}
        let original=unsafe{win32::GetForegroundWindow()};
        if !self.dry_run&&self.target_hwnd.is_none()&&(original.is_null()||ui::is_own_hwnd(original)){return false}
        for unit in text.encode_utf16(){
            if !self.dry_run&&self.target_hwnd.is_none()&&unsafe{win32::GetForegroundWindow()}!=original{return false}
            if self.is_interrupted(){return false}
            if unit==0x000D{continue}
            if unit==0x000A||unit==0x0009{
                let vk=if unit==0x000A{0x0d}else{0x09};
                if !self.begin_key(vk)||!self.release_key(vk){return false}
                continue;
            }
            let gate=self.commit_gate.clone();let Ok(_g)=gate.lock()else{return false};
            if self.is_interrupted()||!self.exact_foreground_ok(){return false}
            if self.dry_run{continue}
            if let Some(dst)=self.focused_hwnd.or(self.target_hwnd){
                let Some(root)=self.initial_target.as_ref()else{return false};let Some(s)=WindowStamp::sample(dst)else{return false};
                if s.pid!=root.pid||!s.enabled(){return false}
                if unsafe{win32::PostMessageW(dst,win32::WM_CHAR,unit as usize,0)}==0{return false}
            }else{
                let packet=|up|win32::INPUT{r#type:win32::INPUT_KEYBOARD,u:win32::INPUT_UNION{ki:win32::KEYBDINPUT{wVk:0,wScan:unit,dwFlags:win32::KEYEVENTF_UNICODE|if up{win32::KEYEVENTF_KEYUP}else{0},time:0,dwExtraInfo:0}}};
                let pair=[packet(false),packet(true)];
                let count=unsafe{win32::SendInput(2,pair.as_ptr(),std::mem::size_of::<win32::INPUT>() as i32)};
                if count!=2{
                    // If only down was accepted send its necessary release, never another down.
                    if count==1{let _=send_inputs(&[packet(true)]);}
                    return false;
                }
            }
            self.mark_delivery();drop(_g);
            #[cfg(not(test))]std::thread::sleep(Duration::from_millis(5));
        }
        !self.is_interrupted()
    }

    fn do_press_key(&mut self,key:&str)->bool{
        if self.is_interrupted(){return false}
        if !self.dry_run&&self.target_hwnd.is_none()&&self.frame_authority.is_none(){
            let kl=key.trim().to_ascii_lowercase();
            if matches!(kl.as_str(),"end"|"home"|"pagedown"|"pgdn"|"pageup"|"pgup"|"up"|"down"|"left"|"right"|"arrowup"|"arrowdown"|"arrowleft"|"arrowright"){
                let(fx,fy)=if self.cur_y<46||self.cur_y>self.frame_h-46{(self.frame_w/2,self.frame_h/2)}else{(self.cur_x,self.cur_y)};
                let(sx,sy)=self.frame_to_screen(fx,fy);ensure_point_window_focused(sx,sy);
            }
        }
        if self.is_interrupted(){return false}
        if let Some(vk)=map_vk(key){
            if self.held_keys.contains(&vk){return false}
            if !self.begin_key(vk){return false}
            self.cancellable_sleep(14);let cancelled=self.is_interrupted();
            let released=self.release_key(vk);released&&!cancelled
        }else if key.chars().count()==1{self.do_text(key)}else{false}
    }

    fn do_hotkey(&mut self,keys:&[String])->bool{
        if self.is_interrupted(){return false}
        if !self.dry_run&&self.target_hwnd.is_none()&&self.frame_authority.is_none(){ensure_browser_focused_for_tab_chord(keys);}
        if self.is_interrupted(){return false}
        let vks:Vec<u16>=keys.iter().filter_map(|k|map_vk(k)).collect();
        if vks.is_empty()||vks.len()!=keys.len(){return false}
        let mut owned=Vec::new();let mut ok=true;
        for vk in vks{
            if self.is_interrupted(){ok=false;break}
            if self.held_keys.contains(&vk){continue}
            if !self.begin_key(vk){ok=false;break}
            owned.push(vk);
            self.cancellable_sleep(8);
        }
        if ok{self.cancellable_sleep(20)}
        if self.is_interrupted(){ok=false}
        for vk in owned.into_iter().rev(){if !self.release_key(vk){ok=false;}}
        ok
    }

    fn send_vk(&self,vk:u16,key_up:bool,pin:Option<&WindowStamp>)->bool{
        let gate=self.commit_gate.clone();
        let _guard=if key_up{None}else{match gate.lock(){Ok(g)=>Some(g),Err(_)=>return false}};
        if !key_up&&(self.is_interrupted()||!self.exact_foreground_ok()){return false}
        if self.dry_run {
            let _ = (vk, key_up);
            return true;
        }
        if let Some(pinned)=pin {
            let dst=pinned.hwnd();
            let msg = if key_up {
                win32::WM_KEYUP
            } else {
                win32::WM_KEYDOWN
            };
            let Some(root)=self.initial_target.as_ref()else{return false};
            let Some(w)=WindowStamp::sample(dst)else{return false};
            if !pinned.identity_eq(&w)||w.pid!=root.pid||(!key_up&&(!w.enabled()||w!=*pinned)){return false}
            let ok=unsafe{win32::PostMessageW(dst,msg,vk as usize,0)!=0};if ok&&!key_up{self.mark_delivery();}return ok;
        }
        if self.target_hwnd.is_some()||self.focused_hwnd.is_some(){return false}
        let mut flags = if key_up { win32::KEYEVENTF_KEYUP } else { 0 };
        if is_extended_vk(vk) {
            flags |= win32::KEYEVENTF_EXTENDEDKEY;
        }
        let ok=send_inputs(&[win32::INPUT {
            r#type: win32::INPUT_KEYBOARD,
            u: win32::INPUT_UNION {
                ki: win32::KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]);if ok&&!key_up{self.mark_delivery();}ok
    }
}

impl Drop for CommandExecutor {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn window_title_raw(hwnd: win32::HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 512];
    let len = unsafe { win32::GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
        .replace('\u{200b}', "")
        .trim()
        .chars()
        .take(96)
        .collect()
}

fn canonical_app_alias(exe: &str, cls: &str, title_lc: &str) -> String {
    if exe == "antigravity.exe" || title_lc.contains("antigravity") {
        "antigravity".to_string()
    } else if exe == "chrome.exe" {
        "chrome".to_string()
    } else if exe == "msedge.exe" {
        "edge".to_string()
    } else if matches!(
        exe,
        "windowsterminal.exe" | "powershell.exe" | "pwsh.exe" | "cmd.exe" | "conhost.exe"
    ) || matches!(cls, "cascadia_hosting_window_class" | "consolewindowclass")
    {
        "wt".to_string()
    } else if cls == "cabinetwclass" || cls == "explorewclass" || title_lc.contains("文件资源管理器") || title_lc.contains("file explorer") {
        "explorer".to_string()
    } else if exe == "codex.exe" {
        "codex".to_string()
    } else if exe == "weixin.exe" || exe == "wechat.exe" {
        "wechat".to_string()
    } else if exe == "qq.exe" {
        "qq".to_string()
    } else if exe == "systemsettings.exe" {
        "settings".to_string()
    } else if !exe.is_empty() {
        exe.strip_suffix(".exe").unwrap_or(exe).to_string()
    } else {
        "window".to_string()
    }
}

/// Captures a lightweight (`< 0.2 ms`) ground-truth Win32 desktop & foreground window snapshot
/// in `[0..1000]` normalized coordinates for live full-duplex grounding AND offline E2E regression alignment.
pub fn snapshot_desktop_context(
    screen_ox: i32,
    screen_oy: i32,
    screen_w: i32,
    screen_h: i32,
) -> Value {
    let sw = screen_w.max(1) as f64;
    let sh = screen_h.max(1) as f64;
    let norm_x = |px: i32| -> i32 {
        (((px - screen_ox) as f64 / sw) * 1000.0).round().clamp(0.0, 1000.0) as i32
    };
    let norm_y = |py: i32| -> i32 {
        (((py - screen_oy) as f64 / sh) * 1000.0).round().clamp(0.0, 1000.0) as i32
    };

    let mut pt = win32::POINT::default();
    let _ = unsafe { win32::GetCursorPos(&mut pt) };
    let cursor_norm = [norm_x(pt.x), norm_y(pt.y)];

    #[derive(Clone)]
    struct WinEntry {
        hwnd: usize,
        app: String,
        exe: String,
        title: String,
        state: &'static str,
        rect_norm: [i32; 4],
    }

    unsafe extern "system" fn enum_cb(hwnd: win32::HWND, lp: win32::LPARAM) -> win32::BOOL {
        let list = &mut *(lp as *mut Vec<WinEntry>);
        if list.len() >= 10 || win32::IsWindowVisible(hwnd) == 0 || ui::is_own_hwnd(hwnd) {
            return 1;
        }
        let ex = win32::GetWindowLongPtrW(hwnd, win32::GWL_EXSTYLE) as u32;
        if (ex & win32::WS_EX_TOOLWINDOW) != 0 {
            return 1;
        }
        let cls = window_class_norm(hwnd);
        if matches!(cls.as_str(), "progman" | "workerw" | "shell_traywnd" | " shell_secondarytraywnd") {
            return 1;
        }
        let title = window_title_raw(hwnd);
        if title.is_empty() && !matches!(cls.as_str(), "cascadia_hosting_window_class" | "consolewindowclass" | "cabinetwclass") {
            return 1;
        }
        let exe = window_exe_norm(hwnd);
        if exe == "opendive.exe" {
            return 1;
        }
        let app = if packaged_codex(hwnd,&exe) {"codex".to_owned()} else {canonical_app_alias(&exe, &cls, &title.to_lowercase())};
        let state = if win32::IsIconic(hwnd) != 0 {
            "minimized"
        } else if win32::IsZoomed(hwnd) != 0 {
            "maximized"
        } else {
            "normal"
        };
        let mut r = win32::RECT::default();
        let _ = win32::GetWindowRect(hwnd, &mut r);
        list.push(WinEntry {
            hwnd: hwnd as usize,
            app,
            exe,
            title,
            state,
            rect_norm: [r.left, r.top, r.right, r.bottom],
        });
        1
    }

    let mut entries: Vec<WinEntry> = Vec::with_capacity(10);
    unsafe {
        let _ = win32::EnumWindows(Some(enum_cb), (&mut entries as *mut Vec<WinEntry>) as win32::LPARAM);
    }
    for e in &mut entries {
        e.rect_norm = [
            norm_x(e.rect_norm[0]),
            norm_y(e.rect_norm[1]),
            norm_x(e.rect_norm[2]),
            norm_y(e.rect_norm[3]),
        ];
    }

    let raw_fg = unsafe { win32::GetForegroundWindow() };
    let fg_entry = if !raw_fg.is_null() && !ui::is_own_hwnd(raw_fg) {
        entries.iter().find(|e| e.hwnd == raw_fg as usize).cloned()
    } else {
        None
    }
    .or_else(|| entries.iter().find(|e| e.state != "minimized").cloned());

    let open_apps: Vec<Value> = entries
        .iter()
        .take(8)
        .map(|e| {
            json!({
                "app": e.app,
                "title": e.title,
                "state": e.state,
                "rect": e.rect_norm,
            })
        })
        .collect();

    if let Some(fg) = fg_entry {
        json!({
            "fg_app": fg.app,
            "fg_exe": fg.exe,
            "fg_title": fg.title,
            "fg_state": fg.state,
            "fg_rect": fg.rect_norm,
            "cursor_norm": cursor_norm,
            "open_apps": open_apps,
        })
    } else {
        json!({
            "fg_app": "desktop",
            "fg_exe": "",
            "fg_title": "",
            "fg_state": "normal",
            "fg_rect": [0, 0, 1000, 1000],
            "cursor_norm": cursor_norm,
            "open_apps": open_apps,
        })
    }
}

pub(super) fn window_title_norm(hwnd: win32::HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 512];
    let len = unsafe { win32::GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
        .replace('\u{200b}', "")
        .to_lowercase()
}

fn window_class_norm(hwnd: win32::HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 256];
    let len = unsafe { win32::GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize]).to_lowercase()
}

pub(super) fn window_exe_full_path(hwnd: win32::HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    unsafe {
        let mut pid: win32::DWORD = 0;
        let _ = win32::GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return String::new();
        }
        let hproc = win32::OpenProcess(win32::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if hproc.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 512];
        let mut sz: win32::DWORD = buf.len() as win32::DWORD;
        let ok = win32::QueryFullProcessImageNameW(hproc, 0, buf.as_mut_ptr(), &mut sz);
        let _ = win32::CloseHandle(hproc);
        if ok == 0 || sz == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..sz as usize])
    }
}

fn codex_identity(exe:&str,family:&str)->bool {
    exe.eq_ignore_ascii_case("chatgpt.exe") && family.eq_ignore_ascii_case("OpenAI.Codex_2p2nqsd0c76g0")
}
fn packaged_codex(h:win32::HWND,exe:&str)->bool {
    if !exe.eq_ignore_ascii_case("chatgpt.exe"){return false}
    #[link(name="kernel32")] extern "system" {
        fn GetPackageFamilyName(handle:win32::HANDLE,len:*mut u32,out:*mut u16)->i32;
    }
    unsafe {
        let mut pid=0;
        win32::GetWindowThreadProcessId(h,&mut pid);
        if pid==0{return false}
        let proc=win32::OpenProcess(win32::PROCESS_QUERY_LIMITED_INFORMATION,0,pid);
        if proc.is_null(){return false}
        let mut buf=[0u16;256];let mut len=buf.len() as u32;
        let status=GetPackageFamilyName(proc,&mut len,buf.as_mut_ptr());
        win32::CloseHandle(proc);
        let mut current=0;
        win32::GetWindowThreadProcessId(h,&mut current);
        status==0 && pid==current && codex_identity(exe,&String::from_utf16_lossy(&buf[..buf.iter().position(|&v|v==0).unwrap_or(buf.len())]))
    }
}
#[test]
fn codex_identity_requires_verified_package_and_gui(){
    assert!(codex_identity("ChatGPT.exe","OpenAI.Codex_2p2nqsd0c76g0"));
    assert!(!codex_identity("chatgpt.exe",""));
    assert!(!codex_identity("chatgpt.exe","OpenAI.ChatGPT_2p2nqsd0c76g0"));
    assert!(!codex_identity("helper.exe","OpenAI.Codex_2p2nqsd0c76g0"));
}
#[test]
#[ignore="requires running packaged Codex desktop"]
fn live_codex_read_only(){
    let windows=known_app_windows(App::Codex).ok().unwrap();
    let desktop=windows.iter().filter(|s|packaged_codex(s.hwnd(),&window_exe_norm(s.hwnd())) && unsafe{win32::IsWindowVisible(s.hwnd())!=0}).collect::<Vec<_>>();
    assert!(!desktop.is_empty());
    for s in desktop {
        let minimized=unsafe{win32::IsIconic(s.hwnd())!=0};
        assert_eq!(WindowStamp::sample(s.hwnd()).is_some(),!minimized);
        assert!(app_matches_stamp(App::Codex,s));
        println!("packaged Codex verified, minimized={minimized}");
        if unsafe{win32::GetForegroundWindow()==s.hwnd()} {
            assert_eq!(snapshot_desktop_context(0,0,1920,1080)["fg_app"],"codex");
        }
    }
}
pub(super) fn app_matches_stamp(app:App,s:&WindowStamp)->bool{
    let h=s.hwnd();
    let p=window_exe_full_path(h);
    if app==App::Codex && packaged_codex(h,std::path::Path::new(&p).file_name().and_then(|x|x.to_str()).unwrap_or("")) {
        return app.valid_main_window(h)
    }
    application_open::exact_path(app,std::path::Path::new(&p)).is_some_and(|q|app.top_window(h,q.file_name().and_then(|n|n.to_str()).unwrap_or("")))
}
fn known_app_windows(app:App)->Result<Vec<WindowStamp>,PointerFault>{
    struct Ctx{app:App,matches:Vec<WindowStamp>,ambiguous:bool}
    unsafe extern "system" fn cb(h:win32::HWND,p:win32::LPARAM)->win32::BOOL{
        let c=&mut *(p as *mut Ctx);
        if ui::is_own_hwnd(h){return 1}
        let Some(stamp)=WindowStamp::sample_any_visibility(h)else{return 1};
        if app_matches_stamp(c.app,&stamp){
            if c.matches.len()>=16{c.ambiguous=true;return 0}c.matches.push(stamp)
        }1
    }
    let mut c=Ctx{app,matches:Vec::new(),ambiguous:false};
    unsafe{win32::EnumWindows(Some(cb),&mut c as *mut Ctx as win32::LPARAM);}
    if c.ambiguous{return Err(PointerFault::Failed("application_target_ambiguous"))}
    c.matches.sort_by_key(|s|s.hwnd);Ok(c.matches)
}
fn window_exe_norm(hwnd: win32::HWND) -> String {
    let full = window_exe_full_path(hwnd);
    if full.is_empty() {
        return String::new();
    }
    full.rsplit(['\\', '/'])
        .next()
        .unwrap_or(&full)
        .to_lowercase()
}

fn restore_iconic_window_uipi_safe(hwnd: win32::HWND) {
    unsafe {
        if win32::IsIconic(hwnd) != 0 {
            let _ = win32::ShowWindow(hwnd, win32::SW_RESTORE);
            std::thread::sleep(Duration::from_millis(25));
            if win32::IsIconic(hwnd) != 0 {
                let _ = win32::PostMessageW(hwnd, win32::WM_SYSCOMMAND, win32::SC_RESTORE, 0);
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
}

fn force_foreground_hwnd(hwnd: win32::HWND) -> bool {
    if hwnd.is_null() || ui::is_own_hwnd(hwnd) {
        return false;
    }
    unsafe {
        if win32::GetForegroundWindow() == hwnd && win32::IsIconic(hwnd) == 0 {
            return true;
        }
        restore_iconic_window_uipi_safe(hwnd);
        let fg = win32::GetForegroundWindow();
        if fg == hwnd && win32::IsIconic(hwnd) == 0 {
            return true;
        }
        let mut target_pid: win32::DWORD = 0;
        let _ = win32::GetWindowThreadProcessId(hwnd, &mut target_pid);
        if target_pid != 0 {
            let _ = win32::AllowSetForegroundWindow(target_pid);
        }
        let cur_tid = win32::GetCurrentThreadId();
        let fg_tid = if !fg.is_null() {
            win32::GetWindowThreadProcessId(fg, std::ptr::null_mut())
        } else {
            0
        };
        let attached = if fg_tid != 0 && fg_tid != cur_tid {
            win32::AttachThreadInput(cur_tid, fg_tid, 1) != 0
        } else {
            false
        };
        let _ = win32::BringWindowToTop(hwnd);
        let _ = win32::SetForegroundWindow(hwnd);
        if attached {
            let _ = win32::AttachThreadInput(cur_tid, fg_tid, 0);
        }
        std::thread::sleep(Duration::from_millis(18));
        if win32::GetForegroundWindow() == hwnd && win32::IsIconic(hwnd) == 0 {
            return true;
        }
        // Windows 11 Foreground Lock unlock via neutral VK_MENU (`0x12`) tap + retry
        let _ = send_inputs(&[
            win32::INPUT {
                r#type: win32::INPUT_KEYBOARD,
                u: win32::INPUT_UNION {
                    ki: win32::KEYBDINPUT {
                        wVk: 0x12,
                        wScan: 0,
                        dwFlags: 0,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            win32::INPUT {
                r#type: win32::INPUT_KEYBOARD,
                u: win32::INPUT_UNION {
                    ki: win32::KEYBDINPUT {
                        wVk: 0x12,
                        wScan: 0,
                        dwFlags: win32::KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ]);
        let _ = win32::BringWindowToTop(hwnd);
        let _ = win32::SetForegroundWindow(hwnd);
        std::thread::sleep(Duration::from_millis(20));
        win32::GetForegroundWindow() == hwnd && win32::IsIconic(hwnd) == 0
    }
}

struct WindowMatchSpec {
    titles: Vec<&'static str>,
    classes: Vec<&'static str>,
    exes: Vec<&'static str>,
    launch: Option<&'static str>,
}

fn find_matching_top_window(
    titles: &[&str],
    classes: &[&str],
    exes: &[&str],
) -> Option<win32::HWND> {
    struct EnumCtx {
        titles: Vec<String>,
        classes: Vec<String>,
        exes: Vec<String>,
        cur_fg: win32::HWND,
        fg_match: Option<win32::HWND>,
        best_normal: Option<win32::HWND>,
        best_iconic: Option<win32::HWND>,
    }
    unsafe extern "system" fn cb(hwnd: win32::HWND, lp: win32::LPARAM) -> win32::BOOL {
        let ctx = &mut *(lp as *mut EnumCtx);
        if win32::IsWindowVisible(hwnd) == 0 || ui::is_own_hwnd(hwnd) {
            return 1;
        }
        let ex = win32::GetWindowLongPtrW(hwnd, win32::GWL_EXSTYLE) as u32;
        if (ex & (win32::WS_EX_TOOLWINDOW | win32::WS_EX_NOACTIVATE)) != 0 {
            return 1;
        }
        let cls = window_class_norm(hwnd);
        if matches!(
            cls.as_str(),
            "progman" | "workerw" | "shell_traywnd" | "shell_secondarytraywnd"
        ) {
            return 1;
        }
        let cls_matched =
            !cls.is_empty() && ctx.classes.iter().any(|c| cls == *c || cls.contains(c));
        let title = window_title_norm(hwnd);
        // Reject titleless background helper/IPC windows (e.g. `qq.exe` / `chrome.exe` dummy HWNDs)
        // unless explicitly matched by top-level window class (such as console/explorer hosts).
        if title.is_empty() && !cls_matched {
            return 1;
        }
        let is_iconic = win32::IsIconic(hwnd) != 0;
        if !is_iconic {
            let mut r = win32::RECT::default();
            let _ = win32::GetWindowRect(hwnd, &mut r);
            if (r.right - r.left) <= 10 || (r.bottom - r.top) <= 10 {
                return 1;
            }
        }
        let exe = if !ctx.exes.is_empty() {
            window_exe_norm(hwnd)
        } else {
            String::new()
        };
        let matched = (!title.is_empty() && ctx.titles.iter().any(|p| title.contains(p)))
            || cls_matched
            || (!exe.is_empty() && ctx.exes.contains(&exe));
        if matched {
            if !is_iconic && hwnd == ctx.cur_fg {
                ctx.fg_match = Some(hwnd);
            } else if !is_iconic {
                if ctx.best_normal.is_none() {
                    ctx.best_normal = Some(hwnd);
                }
            } else if ctx.best_iconic.is_none() {
                ctx.best_iconic = Some(hwnd);
            }
        }
        1
    }
    let cur_fg = unsafe { win32::GetForegroundWindow() };
    let mut ctx = EnumCtx {
        titles: titles.iter().map(|s| s.to_lowercase()).collect(),
        classes: classes.iter().map(|s| s.to_lowercase()).collect(),
        exes: exes.iter().map(|s| s.to_lowercase()).collect(),
        cur_fg,
        fg_match: None,
        best_normal: None,
        best_iconic: None,
    };
    unsafe {
        let _ = win32::EnumWindows(Some(cb), (&mut ctx as *mut EnumCtx) as win32::LPARAM);
    }
    ctx.fg_match.or(ctx.best_normal).or(ctx.best_iconic)
}

fn is_active_window_alias(raw_target: &str) -> bool {
    let t = raw_target.trim().to_lowercase();
    matches!(
        t.as_str(),
        "" | "current"
            | "active"
            | "foreground"
            | "window"
            | "当前"
            | "当前窗口"
            | "这个窗口"
            | "本窗口"
            | "当前页面"
    )
}

fn resolve_target_spec(raw_target: &str) -> WindowMatchSpec {
    let t = raw_target.trim().to_lowercase();
    if t.contains("antigravity") || t.contains("反重力") {
        WindowMatchSpec {
            titles: vec!["antigravity"],
            classes: vec![],
            exes: vec!["antigravity.exe"],
            launch: None,
        }
    } else if t.contains("chrome") || t.contains("谷歌") {
        WindowMatchSpec {
            titles: vec!["google chrome"],
            classes: vec![],
            exes: vec!["chrome.exe"],
            launch: Some("chrome"),
        }
    } else if t.contains("edge") {
        WindowMatchSpec {
            titles: vec!["microsoft edge"],
            classes: vec![],
            exes: vec!["msedge.exe"],
            launch: Some("msedge"),
        }
    } else if t.contains("browser") || t.contains("浏览器") {
        WindowMatchSpec {
            titles: vec!["google chrome", "microsoft edge", "mozilla firefox", "brave"],
            classes: vec![],
            exes: vec!["chrome.exe", "msedge.exe", "firefox.exe", "brave.exe"],
            launch: Some("chrome"),
        }
    } else if t.contains("codex") {
        WindowMatchSpec {
            titles: vec!["codex"],
            classes: vec![],
            exes: vec!["codex.exe"],
            launch: None,
        }
    } else if t.contains("qq") {
        WindowMatchSpec {
            titles: vec!["qq"],
            classes: vec![],
            exes: vec!["qq.exe"],
            launch: None,
        }
    } else if t.contains("wechat") || t.contains("微信") {
        WindowMatchSpec {
            titles: vec!["微信", "wechat"],
            classes: vec![],
            exes: vec!["weixin.exe", "wechat.exe"],
            launch: None,
        }
    } else if t.contains("wt")
        || t.contains("terminal")
        || t.contains("powershell")
        || t.contains("cmd")
        || t.contains("命令行")
        || t.contains("终端")
    {
        // Crucial fix for session_061354: WindowsTerminal changes GetWindowTextW to the running
        // binary path (e.g. `I:\...\opendive.exe`), so match `CASCADIA_HOSTING_WINDOW_CLASS` /
        // `ConsoleWindowClass` and `windowsterminal.exe` / `pwsh.exe` / `powershell.exe` / `cmd.exe`!
        WindowMatchSpec {
            titles: vec!["powershell", "windows terminal", "命令提示符", "cmd.exe"],
            classes: vec!["cascadia_hosting_window_class", "consolewindowclass"],
            exes: vec![
                "windowsterminal.exe",
                "powershell.exe",
                "pwsh.exe",
                "cmd.exe",
                "conhost.exe",
            ],
            launch: Some("wt"),
        }
    } else if t.contains("explorer") || t.contains("资源管理器") || t.contains("文件管理") {
        WindowMatchSpec {
            titles: vec!["文件资源管理器", "file explorer"],
            classes: vec!["cabinetwclass", "explorewclass"],
            exes: vec![],
            launch: Some("explorer"),
        }
    } else if t.contains("settings") || t.contains("ms-settings") || t.contains("设置") {
        WindowMatchSpec {
            titles: vec!["设置", "settings"],
            classes: vec![],
            exes: vec!["systemsettings.exe"],
            launch: Some("ms-settings:"),
        }
    } else if t.contains("notepad") || t.contains("记事本") {
        WindowMatchSpec {
            titles: vec!["记事本", "notepad"],
            classes: vec!["notepad"],
            exes: vec!["notepad.exe"],
            launch: Some("notepad"),
        }
    } else if t.contains("calc") || t.contains("计算器") {
        WindowMatchSpec {
            titles: vec!["计算器", "calculator"],
            classes: vec![],
            exes: vec!["calculatorapp.exe", "calc.exe"],
            launch: Some("calc"),
        }
    } else {
        WindowMatchSpec {
            titles: vec![],
            classes: vec![],
            exes: vec![],
            launch: None,
        }
    }
}

fn find_window_by_target_or_active(
    raw_target: &str,
    pt_hint: Option<(i32, i32)>,
) -> Option<win32::HWND> {
    let trimmed = raw_target.trim();
    if !is_active_window_alias(trimmed) {
        let spec = resolve_target_spec(trimmed);
        if !spec.titles.is_empty() || !spec.classes.is_empty() || !spec.exes.is_empty() {
            if let Some(hw) = find_matching_top_window(&spec.titles, &spec.classes, &spec.exes) {
                return Some(hw);
            }
        } else {
            let owned_pat = trimmed.to_lowercase();
            let exe_pat = format!("{}.exe", owned_pat);
            let t_slice = [owned_pat.as_str()];
            let e_slice = [exe_pat.as_str()];
            if let Some(hw) = find_matching_top_window(&t_slice, &[], &e_slice) {
                return Some(hw);
            }
        }
        return None;
    }
    if let Some((sx, sy)) = pt_hint {
        unsafe {
            let ch = win32::WindowFromPoint(win32::POINT { x: sx, y: sy });
            if !ch.is_null() {
                let root = win32::GetAncestor(ch, win32::GA_ROOT);
                let hw = if root.is_null() { ch } else { root };
                if !ui::is_own_hwnd(hw) {
                    return Some(hw);
                }
            }
        }
    }
    unsafe {
        let fg = win32::GetForegroundWindow();
        if !fg.is_null() && !ui::is_own_hwnd(fg) {
            return Some(fg);
        }
    }
    ui::last_external_foreground_hwnd()
}

/// Idempotent window state controller (`maximize` / `minimize` / `restore`):
/// - `maximize`: NEVER un-maximizes an already-maximized (`IsZoomed != 0`) window!
/// - `minimize`: minimizes cleanly (with `WM_SYSCOMMAND` fallback).
/// - `restore`: restores from minimized or maximized state.
fn apply_idempotent_window_state(
    op: &str,
    raw_target: &str,
    pt_hint: Option<(i32, i32)>,
) -> bool {
    let Some(hwnd) = find_window_by_target_or_active(raw_target, pt_hint) else {
        return false;
    };
    unsafe {
        match op {
            "maximize" => {
                restore_iconic_window_uipi_safe(hwnd);
                let _ = force_foreground_hwnd(hwnd);
                if win32::IsZoomed(hwnd) == 0 {
                    let _ = win32::ShowWindow(hwnd, win32::SW_MAXIMIZE);
                    std::thread::sleep(Duration::from_millis(20));
                    if win32::IsZoomed(hwnd) == 0 {
                        let _ =
                            win32::PostMessageW(hwnd, win32::WM_SYSCOMMAND, win32::SC_MAXIMIZE, 0);
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                true
            }
            "minimize" => {
                if win32::IsIconic(hwnd) == 0 {
                    let _ = win32::ShowWindow(hwnd, win32::SW_MINIMIZE);
                    std::thread::sleep(Duration::from_millis(20));
                    if win32::IsIconic(hwnd) == 0 {
                        let _ =
                            win32::PostMessageW(hwnd, win32::WM_SYSCOMMAND, win32::SC_MINIMIZE, 0);
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                true
            }
            "restore" => {
                if win32::IsIconic(hwnd) != 0 {
                    restore_iconic_window_uipi_safe(hwnd);
                } else if win32::IsZoomed(hwnd) != 0 {
                    let _ = win32::ShowWindow(hwnd, win32::SW_RESTORE);
                    std::thread::sleep(Duration::from_millis(20));
                    if win32::IsZoomed(hwnd) != 0 {
                        let _ =
                            win32::PostMessageW(hwnd, win32::WM_SYSCOMMAND, win32::SC_RESTORE, 0);
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                let _ = force_foreground_hwnd(hwnd);
                true
            }
            _ => false,
        }
    }
}

fn wake_hidden_tray_app(titles: &[&str], exes: &[&str]) -> bool {
    if exes.is_empty() {
        return false;
    }
    struct TrayScan {
        titles: Vec<String>,
        exes: Vec<String>,
        hidden_main_hwnd: Option<win32::HWND>,
        exe_full_path: String,
    }
    unsafe extern "system" fn tray_cb(hwnd: win32::HWND, lp: win32::LPARAM) -> win32::BOOL {
        let st = &mut *(lp as *mut TrayScan);
        if ui::is_own_hwnd(hwnd) {
            return 1;
        }
        let full = window_exe_full_path(hwnd);
        if full.is_empty() {
            return 1;
        }
        let exe_lc = full
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&full)
            .to_lowercase();
        if !st.exes.contains(&exe_lc) {
            return 1;
        }
        if st.exe_full_path.is_empty() {
            st.exe_full_path = full;
        }
        let title = window_title_norm(hwnd);
        if !title.is_empty() && st.titles.iter().any(|t| title == *t || title.contains(t)) {
            let mut r = win32::RECT::default();
            let _ = win32::GetWindowRect(hwnd, &mut r);
            if (r.right - r.left) >= 180 && (r.bottom - r.top) >= 140 && st.hidden_main_hwnd.is_none() {
                st.hidden_main_hwnd = Some(hwnd);
            }
        }
        1
    }
    let mut scan = TrayScan {
        titles: titles.iter().map(|s| s.to_lowercase()).collect(),
        exes: exes.iter().map(|s| s.to_lowercase()).collect(),
        hidden_main_hwnd: None,
        exe_full_path: String::new(),
    };
    unsafe {
        let _ = win32::EnumWindows(Some(tray_cb), (&mut scan as *mut TrayScan) as win32::LPARAM);
    }

    // 1. Re-invoke the running single-instance binary (WeChat 4.0 `Weixin.exe` / `QQ.exe` / `Codex.exe`
    //    natively wake their main window from the system tray via single-instance IPC mutex!)
    if !scan.exe_full_path.is_empty() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if std::process::Command::new(&scan.exe_full_path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .is_ok()
        {
            std::thread::sleep(Duration::from_millis(160));
            if let Some(vis_hwnd) = find_matching_top_window(titles, &[], exes) {
                return force_foreground_hwnd(vis_hwnd);
            }
            return true;
        }
    }

    // 2. Direct Win32 `SW_RESTORE` fallback on hidden main HWND
    if let Some(hw) = scan.hidden_main_hwnd {
        unsafe {
            let _ = win32::ShowWindow(hw, win32::SW_RESTORE);
            std::thread::sleep(Duration::from_millis(30));
        }
        return force_foreground_hwnd(hw);
    }
    false
}

fn focus_or_launch_target(raw_target: &str) -> bool {
    let t = raw_target.trim().to_lowercase();
    if t.is_empty() {
        return false;
    }
    let spec = resolve_target_spec(&t);
    let found = if !spec.titles.is_empty() || !spec.classes.is_empty() || !spec.exes.is_empty() {
        find_matching_top_window(&spec.titles, &spec.classes, &spec.exes)
    } else {
        let exe_pat = format!("{}.exe", t);
        let t_slice = [t.as_str()];
        let e_slice = [exe_pat.as_str()];
        find_matching_top_window(&t_slice, &[], &e_slice)
    };

    if let Some(hwnd) = found {
        unsafe {
            // 1. Idempotent 0ms fast-path if already foreground and not minimized!
            if win32::GetForegroundWindow() == hwnd && win32::IsIconic(hwnd) == 0 {
                return true;
            }
            // 2. Un-minimize minimized taskbar windows (QQ / WeChat / Chrome) with UIPI SC_RESTORE fallback
            if win32::IsIconic(hwnd) != 0 {
                let _ = win32::ShowWindow(hwnd, win32::SW_RESTORE);
                std::thread::sleep(Duration::from_millis(25));
                if win32::IsIconic(hwnd) != 0 {
                    let _ = win32::PostMessageW(hwnd, win32::WM_SYSCOMMAND, win32::SC_RESTORE, 0);
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
        }
        // 3. AllowSetForegroundWindow + BringWindowToTop + SetForegroundWindow
        return force_foreground_hwnd(hwnd);
    }

    // 4. Tray-hidden wake-up (`IsWindowVisible == 0` when WeChat / QQ / Codex is closed `[X]` to system tray!)
    if !spec.exes.is_empty() && wake_hidden_tray_app(&spec.titles, &spec.exes) {
        return true;
    }
    if let Some(cmd_str) = spec.launch {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let ok = std::process::Command::new("cmd")
            .args(["/C", "start", "", cmd_str])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .is_ok();
        if ok {
            std::thread::sleep(Duration::from_millis(250));
        }
        return ok;
    }
    false
}

fn ensure_browser_focused_for_tab_chord(keys: &[String]) {
    if keys.len() < 2 {
        return;
    }
    let lower: Vec<String> = keys.iter().map(|s| s.trim().to_ascii_lowercase()).collect();
    let has_ctrl = lower
        .iter()
        .any(|k| k == "ctrl" || k == "control" || k == "lctrl" || k == "rctrl");
    if !has_ctrl {
        return;
    }
    let last = lower.last().map(String::as_str).unwrap_or("");
    let is_tab_chord = matches!(
        last,
        "t" | "w" | "tab" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "l" | "r"
    );
    if !is_tab_chord {
        return;
    }
    let fg = unsafe { win32::GetForegroundWindow() };
    let fg_title = window_title_norm(fg);
    let fg_cls = window_class_norm(fg);
    let fg_exe = window_exe_norm(fg);
    let already_tabbed_app = [
        "google chrome",
        "microsoft edge",
        "mozilla firefox",
        "brave",
        "powershell",
        "windows terminal",
        "文件资源管理器",
        "file explorer",
    ]
    .iter()
    .any(|p| fg_title.contains(p))
        || matches!(
            fg_cls.as_str(),
            "cascadia_hosting_window_class" | "cabinetwclass"
        )
        || matches!(
            fg_exe.as_str(),
            "chrome.exe" | "msedge.exe" | "firefox.exe" | "brave.exe" | "windowsterminal.exe"
        );
    if already_tabbed_app {
        return;
    }
    if let Some(browser_hwnd) = find_matching_top_window(
        &["google chrome", "microsoft edge", "brave", "mozilla firefox"],
        &[],
        &["chrome.exe", "msedge.exe", "brave.exe", "firefox.exe"],
    ) {
        let _ = force_foreground_hwnd(browser_hwnd);
    }
}

fn ensure_point_window_focused(sx: i32, sy: i32) {
    unsafe {
        let child = win32::WindowFromPoint(win32::POINT { x: sx, y: sy });
        if child.is_null() {
            return;
        }
        let root = win32::GetAncestor(child, win32::GA_ROOT);
        let target = if root.is_null() { child } else { root };
        if ui::is_own_hwnd(target) {
            ui::restore_external_foreground();
            return;
        }
        let ex = win32::GetWindowLongPtrW(target, win32::GWL_EXSTYLE) as u32;
        if (ex & win32::WS_EX_TOOLWINDOW) != 0 || (ex & win32::WS_EX_NOACTIVATE) != 0 {
            return;
        }
        let fg = win32::GetForegroundWindow();
        if fg != target {
            let _ = force_foreground_hwnd(target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_dry_executor() -> CommandExecutor {
        let mut ex = CommandExecutor::new(
            1280,
            720,
            0,
            0,
            1920,
            1080,
            None,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        ex.dry_run = true;
        ex
    }

    #[test]
    fn test_coord_scaling() {
        let ex = new_dry_executor();
        assert_eq!(ex.frame_to_screen(640, 360), (960, 540));
        assert_eq!(ex.frame_to_screen(0, 0), (0, 0));
        assert_eq!(ex.frame_to_screen(1280, 720), (1919, 1079));
    }

    #[test]
    fn test_hold_persists_until_release() {
        let mut ex = new_dry_executor();
        let out_hold = ex.execute(&json!({ "type": "hold", "key": "ctrl" }));
        assert_eq!(out_hold.status, "succeeded");
        assert!(ex.held_keys.contains(&0x11));

        let out_press = ex.execute(&json!({ "type": "press", "key": "c" }));
        assert_eq!(out_press.status, "succeeded");
        assert!(ex.held_keys.contains(&0x11));

        let out_rel = ex.execute(&json!({ "type": "release" }));
        assert_eq!(out_rel.status, "succeeded");
        assert!(ex.held_keys.is_empty());
    }

    #[test]
    fn test_stateful_and_path_drag() {
        let mut ex = new_dry_executor();
        // 1. Official stateful drag -> move(with speed) -> release
        let out_drag = ex.execute(&json!({ "type": "drag", "button": "left" }));
        assert_eq!(out_drag.status, "succeeded");
        assert!(ex.held_buttons.contains("left"));

        let out_move = ex.execute(&json!({ "type": "move", "x": 590, "y": 634, "speed": 2600 }));
        assert_eq!(out_move.status, "succeeded");
        assert_eq!((ex.cur_x, ex.cur_y), (590, 634));
        assert!(ex.held_buttons.contains("left"));

        let out_rel = ex.execute(&json!({ "type": "release" }));
        assert_eq!(out_rel.status, "succeeded");
        assert!(ex.held_buttons.is_empty());

        // 2. OpenDive DSL `path` drag MUST execute and auto-release (fixing G-03!)
        let out_path = ex.execute(&json!({
            "type": "computer.drag",
            "button": "left",
            "speed": 2600,
            "path": [
                {"x": {"absolute": 320}, "y": {"absolute": 400}},
                {"x": {"absolute": 720}, "y": {"absolute": 400}}
            ]
        }));
        assert_eq!(out_path.status, "succeeded");
        assert_eq!((ex.cur_x, ex.cur_y), (720, 400));
        assert!(ex.held_buttons.is_empty());
    }

    #[test]
    fn test_rtt_sleep_credit_and_idempotent_verbs() {
        let mut ex = new_dry_executor();
        ex.rtt_credit_ms = 250;
        let out_sleep = ex.execute(&json!({ "type": "sleep", "ms": 200 }));
        assert_eq!(out_sleep.status, "succeeded");
        assert_eq!(ex.rtt_credit_ms, 50);

        let out_max = ex.execute(&json!({ "type": "computer.maximize", "target": "chrome" }));
        assert_eq!(out_max.status, "succeeded");

        let out_erase = ex.execute(&json!({ "type": "computer.ink", "tool": "eraser" }));
        assert_eq!(out_erase.ui_note, Some(String::new()));
    }

    #[test]
    fn test_confirm_and_canvas_list_outputs() {
        let mut ex = new_dry_executor();
        let out_confirm = ex.execute(&json!({ "type": "confirm", "x": 400, "y": 300 }));
        assert_eq!(out_confirm.status, "succeeded");
        assert_eq!(out_confirm.output, Some(json!({ "review": "elapsed" })));

        let out_canvas = ex.execute(&json!({ "type": "canvas.list" }));
        assert_eq!(out_canvas.status, "succeeded");
        assert_eq!(out_canvas.output, Some(json!({ "canvases": [] })));
    }

    #[test]
    fn test_inspect_v10_output_json_contract() {
        use crate::input::protocol::{build_command_results_json, CommandResult};
        use std::time::Instant;

        // 1. Dry-run without fence returns deterministic v10 JSON keys
        let mut ex = new_dry_executor();
        let out_mock = ex.execute(&json!({ "type": "computer.inspect" }));
        assert_eq!(out_mock.status, "succeeded");
        let v_mock = out_mock.output.expect("inspect must populate output JSON");
        assert_eq!(v_mock["fence_rel_ms"], json!(0));
        assert_eq!(v_mock["fence_seq"], json!(0));
        assert_eq!(v_mock["screen_mad"], json!(0.0));
        assert_eq!(v_mock["tile_max_mad"], json!(0.0));

        // 2. Dry-run with FrameFence evaluates real action baseline -> fresh frame diff
        let fence = FrameFence::new();
        let (w, h) = (320usize, 180usize);
        let t0 = Instant::now();
        let base_bgr = vec![20u8; w * h * 3];
        fence.notify_pushed_frame(
            1,
            1000,
            t0,
            t0,
            Some(Arc::new(base_bgr.clone())),
            w,
            h,
            Some((160, 90)),
        );
        ex.frame_fence = Some(fence.clone());

        // Executing `press("down")` automatically snapshots baseline before the action
        let out_press = ex.execute(&json!({ "type": "computer.press", "key": "down" }));
        assert_eq!(out_press.status, "succeeded");
        assert!(ex.has_pending_action_baseline);

        // Simulate 1 tile changing by +32 after `press("down")`
        let mut post_bgr = base_bgr;
        for y in 0..45 {
            for x in 0..40 {
                let off = (y * w + x) * 3;
                post_bgr[off] = 52;
                post_bgr[off + 1] = 52;
                post_bgr[off + 2] = 52;
            }
        }
        fence.notify_pushed_frame(
            2,
            1090,
            t0 + Duration::from_millis(85),
            t0 + Duration::from_millis(90),
            Some(Arc::new(post_bgr)),
            w,
            h,
            Some((160, 90)),
        );

        let out_insp = ex.execute(&json!({ "type": "computer.inspect" }));
        assert_eq!(out_insp.status, "succeeded");
        assert!(!ex.has_pending_action_baseline);
        let out_json = out_insp.output.clone().expect("inspect output present");
        assert_eq!(out_json["fence_rel_ms"], json!(90));
        assert_eq!(out_json["fence_seq"], json!(2));
        assert_eq!(out_json["tile_max_mad"], json!(32.0));
        let s_mad = out_json["screen_mad"].as_f64().unwrap();
        assert!(
            (s_mad - 1.06).abs() < 0.05,
            "expected cursor-masked global screen_mad ~1.06, got {}",
            s_mad
        );

        // Verify wire serialization in `computer.command.results`
        let wire = build_command_results_json(&[CommandResult {
            turn_epoch:None,
            command_id: "cmd_insp_1".to_string(),
            status: out_insp.status,
            timestamp: Some(123456),
            code: out_insp.code,
            output: out_insp.output,
        }]);
        let parsed: Value = serde_json::from_str(&wire).unwrap();
        let res0_out = &parsed["results"][0]["output"];
        assert!(res0_out.get("fence_rel_ms").is_some());
        assert!(res0_out.get("fence_seq").is_some());
        assert!(res0_out.get("screen_mad").is_some());
        assert!(res0_out.get("tile_max_mad").is_some());
    }
    #[test]
    fn p0_cancel_before_down_never_emits_click(){
        let mut ex=new_dry_executor();ex.hooks.cancel_after_movecount=Some(1);
        let r=ex.execute(&json!({"type":"click","x":600,"y":400}));
        assert_eq!(r.status,"interrupted");assert_eq!(r.code,Some("cancelled_before_commit"));
        assert_eq!(&*ex.hooks.trace.borrow(),&["move"]);
    }
    #[test]
    fn p0_target_changed_or_move_failed_no_down(){
        for target in [true,false]{
            let mut ex=new_dry_executor();ex.hooks.target_changed=target;ex.hooks.fail_move=!target;
            let r=ex.execute(&json!({"type":"click","x":600,"y":400}));
            assert_eq!(r.status,"failed");assert!(!ex.hooks.trace.borrow().contains(&"down"));
        }
    }
    #[test]
    fn p0_cancel_after_down_only_owned_release(){
        let mut ex=new_dry_executor();ex.hooks.cancel_after_down=true;
        let r=ex.execute(&json!({"type":"double_click","x":600,"y":400}));
        assert_eq!(r.code,Some("commit_uncertain"));assert_eq!(&*ex.hooks.trace.borrow(),&["move","down","up"]);assert!(ex.held_buttons.is_empty());
    }
    #[test]
    fn p0_cancel_after_first_up_never_second_down(){
        let mut ex=new_dry_executor();ex.hooks.cancel_after_up=true;
        let r=ex.execute(&json!({"type":"double_click","x":601,"y":401}));
        assert_eq!(r.code,Some("commit_uncertain"));assert_eq!(&*ex.hooks.trace.borrow(),&["move","down","up"]);
    }
    #[test]
    fn p0_release_failure_not_success_owns_pending_release(){
        let mut ex=new_dry_executor();ex.hooks.fail_up=true;
        let r=ex.execute(&json!({"type":"click","x":500,"y":220}));
        assert_eq!(r.code,Some("commit_uncertain"));assert!(ex.held_buttons.contains("left"));
        assert_eq!(&*ex.hooks.trace.borrow(),&["move","down","up"]);
        ex.hooks.fail_up=false;assert!(ex.release_all());assert!(ex.held_buttons.is_empty());
        assert_eq!(&*ex.hooks.trace.borrow(),&["move","down","up","up"]);
    }
    #[test]
    fn p0_drag_path_interrupted_releases_once(){
        let mut ex=new_dry_executor();ex.hooks.cancel_after_movecount=Some(2);
        let r=ex.execute(&json!({"type":"drag","points":[[100,100],[300,300],[400,400]]}));
        assert_eq!(r.code,Some("commit_uncertain"));assert_eq!(&*ex.hooks.trace.borrow(),&["move","down","move","up"]);assert!(ex.held_buttons.is_empty());
    }
    #[test]
    fn p0_invalid_waypoint_and_bad_coord_never_down(){
        let mut ex=new_dry_executor();
        let r=ex.execute(&json!({"type":"drag","points":[[100,100],[10000,300],[400,400]]}));
        assert_eq!(r.code,Some("invalid_drag_path"));assert!(ex.hooks.trace.borrow().is_empty());
        let r=ex.execute(&json!({"type":"click","x":790,"y":1000}));
        assert_eq!(r.code,Some("invalid_frame_coordinate"));assert!(ex.hooks.trace.borrow().is_empty());
    }
    #[test]
    fn p0_scroll_cancel_after_first_pulse_no_more(){
        let mut ex=new_dry_executor();ex.hooks.scroll_cancel_after_first=true;
        let r=ex.execute(&json!({"type":"scroll","x":400,"y":300,"dy":1200,"dx":120}));
        assert_eq!(r.code,Some("commit_uncertain"));assert_eq!(&*ex.hooks.trace.borrow(),&["move","scroll"]);
    }
    #[test]
    fn p0_new_turn_after_block_legacy_confirm_denied(){
        let mut ex=new_dry_executor();let floor=Arc::new(AtomicU64::new(4));ex.server_cancel_through=Some(floor);ex.active_server_turn=4;ex.custom_safety=true;
        let r=ex.execute(&json!({"type":"click","x":400,"y":300}));assert_eq!(r.code,Some("cancelled_before_commit"));assert!(ex.hooks.trace.borrow().is_empty());
        ex.active_server_turn=5;let r=ex.execute(&json!({"type":"confirm","ms":0}));assert_eq!(r.code,Some("confirmation_not_approved"));assert_eq!(r.output.unwrap()["review"],"not_supported");
        let r=ex.execute(&json!({"type":"click","x":400,"y":300}));assert_eq!(r.status,"succeeded");assert_eq!(&*ex.hooks.trace.borrow(),&["move","down","up"]);
    }
    #[test]
    fn p0_inspect_real_fence_timeout_not_success(){
        let mut ex=new_dry_executor();ex.dry_run=false;ex.frame_fence=Some(FrameFence::new());
        let r=ex.execute(&json!({"type":"inspect"}));
        assert_eq!(r.status,"failed");assert_eq!(r.code,Some("inspect_timeout"));
        let o=r.output.unwrap();assert_eq!(o["timed_out"],true);assert_eq!(o["fence_valid"],false);assert_eq!(o["decode_verified"],false);
    }

}

pub(crate) fn current_browser()->Option<WindowStamp>{
    let w=WindowStamp::sample(unsafe{win32::GetForegroundWindow()})?;
    (app_matches_stamp(App::Chrome,&w)||app_matches_stamp(App::Edge,&w)).then_some(w)
}

fn caption_matches(op:&str,hit:usize,zoomed:bool)->bool{
    matches!((op,hit,zoomed),("minimize",8,_)|("maximize",9,false)|("restore",9,true))
}
fn caption_hit(h:win32::HWND,point:(i32,i32),op:&str)->bool{
    #[link(name="user32")] extern "system" {
        fn SendMessageTimeoutW(h:win32::HWND,msg:u32,w:usize,l:isize,flags:u32,ms:u32,out:*mut usize)->isize;
    }
    let (Ok(x),Ok(y))=(i16::try_from(point.0),i16::try_from(point.1)) else{return false};
    let packed=(x as u16 as u32)|((y as u16 as u32)<<16);
    let mut hit=0;
    unsafe { SendMessageTimeoutW(h,win32::WM_NCHITTEST,0,packed as isize,0x22,120,&mut hit)!=0 &&
        caption_matches(op,hit,win32::IsZoomed(h)!=0) }
}
#[test]
fn visual_caption_never_accepts_close_or_client_area(){
    for op in ["minimize","maximize","restore"]{
        for h in [0,1,2,20]{assert!(!caption_matches(op,h,false));}
    }
    assert!(caption_matches("minimize",8,true));
    assert!(caption_matches("maximize",9,false));
    assert!(caption_matches("restore",9,true));
    assert!(!caption_matches("maximize",9,true));
    assert!(!caption_matches("restore",9,false));
}
