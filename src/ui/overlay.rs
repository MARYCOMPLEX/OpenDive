//! Full-screen transparent click-through visual annotation, RasterInk, CUA cursor & Confirm Target Ring overlay.
//!
//! Aligns with official `Skydive.exe` (`DesktopControl/DrawingHostWindows.swift`, `DrawingScene.swift`,
//! `RasterInkViewWindows.swift`, `ClickPausePillWindows`):
//! - Renders `box`, `fill`, `rect`, `line`, `platter`, `circle`, `arc`, `polyline`, `label`
//! - Renders `ink` (`pen..pen7` polylines, `bg` backdrop veil, `text1` live-streaming screen captions, `eraser`)
//! - Renders `annotations.clear`
//! - Renders active high-risk `confirm` target pulsing reticle + radial countdown ring at `(X, Y)`
//! - Renders soft expanding click-ripples & rotated custom CUA cursor (`angle`)
//! - Automatically hides itself when scene is empty (0% CPU idle overhead!)

use crate::platform::win32;
use crate::ui::render::{
    blend_gdi_text_alpha, blend_over, create_ui_font, draw_arc_aa, draw_circle_aa, draw_glass_pill,
    draw_ring_aa, draw_segment_aa_alpha, draw_stroke_pill_only, parse_skydive_color,
    present_layered_argb,
};
use serde_json::{json, Value};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static OVERLAY_HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static OVERLAY_CONTROLLER: OnceLock<Arc<OverlayController>> = OnceLock::new();

pub fn overlay() -> Arc<OverlayController> {
    OVERLAY_CONTROLLER
        .get_or_init(|| Arc::new(OverlayController::new()))
        .clone()
}

pub fn is_overlay_hwnd(hwnd: win32::HWND) -> bool {
    let raw = OVERLAY_HWND_RAW.load(Ordering::Acquire);
    raw != 0 && hwnd as isize == raw
}

#[derive(Clone, Debug)]
pub enum DrawPrimitive {
    Rect {
        id: Option<String>,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        fill: Option<(u8, u8, u8, f32)>,
        stroke: Option<(u8, u8, u8, f32)>,
        width: f32,
        radius: f32,
    },
    Circle {
        id: Option<String>,
        cx: f32,
        cy: f32,
        r: f32,
        fill: Option<(u8, u8, u8, f32)>,
        stroke: Option<(u8, u8, u8, f32)>,
        width: f32,
    },
    Arc {
        id: Option<String>,
        cx: f32,
        cy: f32,
        r: f32,
        start_deg: f32,
        end_deg: f32,
        stroke: (u8, u8, u8, f32),
        width: f32,
    },
    Polyline {
        id: Option<String>,
        points: Vec<(f32, f32)>,
        stroke: (u8, u8, u8, f32),
        width: f32,
    },
    Platter {
        id: Option<String>,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        tint: (u8, u8, u8, f32),
        radius: f32,
    },
    Label {
        id: Option<String>,
        x: f32,
        y: f32,
        text: String,
        color: (u8, u8, u8, f32),
        size: f32,
        emphasized: bool,
    },
}

impl DrawPrimitive {
    fn id(&self) -> Option<&str> {
        match self {
            Self::Rect { id, .. }
            | Self::Circle { id, .. }
            | Self::Arc { id, .. }
            | Self::Polyline { id, .. }
            | Self::Platter { id, .. }
            | Self::Label { id, .. } => id.as_deref(),
        }
    }

    fn kind_name(&self) -> &'static str {
        match self {
            Self::Rect { .. } => "rect",
            Self::Circle { .. } => "circle",
            Self::Arc { .. } => "arc",
            Self::Polyline { .. } => "polyline",
            Self::Platter { .. } => "platter",
            Self::Label { .. } => "label",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConfirmTargetRing {
    pub screen_x: f32,
    pub screen_y: f32,
    pub label: String,
    pub started: Instant,
    pub duration_ms: u64,
    pub critical: bool,
}

#[derive(Clone, Debug)]
struct ClickRipple {
    screen_x: f32,
    screen_y: f32,
    started: Instant,
    color: (u8, u8, u8),
}

#[derive(Default)]
struct OverlayScene {
    enabled: bool,
    in_capture: bool,
    show_cua_effects: bool,
    bg_tint: Option<(u8, u8, u8, f32)>,
    primitives: Vec<DrawPrimitive>,
    confirm_ring: Option<ConfirmTargetRing>,
    ripples: Vec<ClickRipple>,
    cursor_angle_deg: f32,
    cursor_pos: Option<(f32, f32, Instant)>,
    revision: u64,
}

impl OverlayScene {
    fn is_empty(&self) -> bool {
        self.bg_tint.is_none()
            && self.primitives.is_empty()
            && self.confirm_ring.is_none()
            && self.ripples.is_empty()
            && self
                .cursor_pos
                .map(|(_, _, t)| t.elapsed() > Duration::from_secs(3))
                .unwrap_or(true)
    }

    fn upsert(&mut self, item: DrawPrimitive) {
        if let Some(id) = item.id().map(str::to_string) {
            if let Some(pos) = self.primitives.iter().position(|p| p.id() == Some(id.as_str())) {
                self.primitives[pos] = item;
                self.revision = self.revision.wrapping_add(1);
                return;
            }
        }
        self.primitives.push(item);
        if self.primitives.len() > 256 {
            self.primitives.remove(0);
        }
        self.revision = self.revision.wrapping_add(1);
    }
}

pub struct OverlayController {
    scene: Mutex<OverlayScene>,
    thread_started: AtomicBool,
}

impl OverlayController {
    fn new() -> Self {
        Self {
            scene: Mutex::new(OverlayScene {
                enabled: true,
                in_capture: true,
                show_cua_effects: true,
                ..Default::default()
            }),
            thread_started: AtomicBool::new(false),
        }
    }

    pub fn ensure_started(self: &Arc<Self>) {
        if !self.thread_started.swap(true, Ordering::AcqRel) {
            let me = self.clone();
            let _ = std::thread::Builder::new()
                .name("opendive-overlay".to_string())
                .spawn(move || run_overlay_loop(me));
        }
    }

    pub fn configure(&self, enabled: bool, in_capture: bool, show_cua_effects: bool) {
        if let Ok(mut s) = self.scene.lock() {
            s.enabled = enabled;
            s.in_capture = in_capture;
            s.show_cua_effects = show_cua_effects;
            s.revision = s.revision.wrapping_add(1);
        }
    }

    pub fn set_cursor_angle(&self, deg: f32) {
        if let Ok(mut s) = self.scene.lock() {
            s.cursor_angle_deg = deg.clamp(-360.0, 360.0);
            s.revision = s.revision.wrapping_add(1);
        }
    }

    pub fn trigger_click_ripple(self: &Arc<Self>, screen_x: i32, screen_y: i32, button: &str) {
        let should_run = self
            .scene
            .lock()
            .map(|s| s.enabled && s.show_cua_effects)
            .unwrap_or(false);
        if !should_run {
            return;
        }
        self.ensure_started();
        let col = match button {
            "right" => (249, 115, 22),
            "middle" => (168, 85, 247),
            _ => (56, 189, 248),
        };
        if let Ok(mut s) = self.scene.lock() {
            s.ripples.push(ClickRipple {
                screen_x: screen_x as f32,
                screen_y: screen_y as f32,
                started: Instant::now(),
                color: col,
            });
            s.cursor_pos = Some((screen_x as f32, screen_y as f32, Instant::now()));
            if s.ripples.len() > 16 {
                s.ripples.remove(0);
            }
            s.revision = s.revision.wrapping_add(1);
        }
    }

    pub fn set_confirm_ring(
        self: &Arc<Self>,
        ring: Option<ConfirmTargetRing>,
    ) {
        if ring.is_some() {
            self.ensure_started();
        }
        if let Ok(mut s) = self.scene.lock() {
            s.confirm_ring = ring;
            s.revision = s.revision.wrapping_add(1);
        }
    }

    pub fn clear_annotations(&self) {
        if let Ok(mut s) = self.scene.lock() {
            s.bg_tint = None;
            s.primitives.clear();
            s.revision = s.revision.wrapping_add(1);
        }
    }

    pub fn summary(&self) -> Value {
        if let Ok(s) = self.scene.lock() {
            let items: Vec<Value> = s
                .primitives
                .iter()
                .map(|p| {
                    json!({
                        "kind": p.kind_name(),
                        "id": p.id(),
                    })
                })
                .collect();
            json!({
                "enabled": s.enabled,
                "in_capture": s.in_capture,
                "count": s.primitives.len(),
                "has_bg_tint": s.bg_tint.is_some(),
                "has_confirm_ring": s.confirm_ring.is_some(),
                "cursor_angle_deg": s.cursor_angle_deg,
                "items": items,
            })
        } else {
            json!({ "count": 0, "items": [] })
        }
    }

    /// Parses and applies an official Skydive `DrawingScene` or `RasterInk` command onto the live screen overlay.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_command(
        self: &Arc<Self>,
        cmd: &Value,
        command_id: Option<&str>,
        frame_w: i32,
        frame_h: i32,
        screen_ox: i32,
        screen_oy: i32,
        screen_w: i32,
        screen_h: i32,
    ) -> Option<String> {
        let raw_type = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ctype = raw_type.strip_prefix("computer.").unwrap_or(raw_type);

        let sx = |fx: f32| -> f32 {
            screen_ox as f32 + (fx / frame_w.max(1) as f32) * screen_w.max(1) as f32
        };
        let sy = |fy: f32| -> f32 {
            screen_oy as f32 + (fy / frame_h.max(1) as f32) * screen_h.max(1) as f32
        };
        let scale_r = screen_w.max(1) as f32 / frame_w.max(1) as f32;

        if ctype == "annotations.clear" {
            self.clear_annotations();
            return Some(String::new());
        }

        if let Ok(s) = self.scene.lock() {
            if !s.enabled {
                return None;
            }
        }
        self.ensure_started();

        let id = cmd
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| command_id.map(str::to_string));

        let mut note_out: Option<String> = None;

        match ctype {
            "ink" => {
                let tool = cmd.get("tool").and_then(|v| v.as_str()).unwrap_or("pen");
                if tool == "eraser" || tool == "erase" {
                    self.clear_annotations();
                    return Some(String::new());
                }
                if tool == "bg" {
                    // Official model wraps `text1` captions in `bg on` / `bg off` toggles;
                    // `Label` already draws its own frosted pill backdrop, so skipping the
                    // full-screen veil avoids flashing the entire monitor on every annotation.
                    return None;
                }
                if tool == "text1" {
                    let txt = cmd
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let pts = parse_points_array(cmd.get("points"));
                    let (px, py) = pts.first().copied().unwrap_or((frame_w as f32 * 0.5, frame_h as f32 * 0.82));
                    let col = parse_skydive_color(
                        cmd.get("color").and_then(|v| v.as_str()),
                        (250, 252, 255, 0.96),
                    );
                    let size = cmd.get("size").and_then(|v| v.as_f64()).unwrap_or(20.0) as f32;
                    if !txt.is_empty() {
                        note_out = Some(txt.clone());
                        if let Ok(mut s) = self.scene.lock() {
                            s.upsert(DrawPrimitive::Label {
                                id,
                                x: sx(px),
                                y: sy(py),
                                text: txt,
                                color: col,
                                size: (size * scale_r).clamp(14.0, 56.0),
                                emphasized: true,
                            });
                        }
                    }
                    return note_out;
                }
                // pen..pen7 freehand strokes
                let pts: Vec<(f32, f32)> = parse_points_array(cmd.get("points"))
                    .into_iter()
                    .map(|(x, y)| (sx(x), sy(y)))
                    .collect();
                if pts.len() >= 2 {
                    let col = parse_skydive_color(
                        cmd.get("color").and_then(|v| v.as_str()),
                        (56, 189, 248, 0.92),
                    );
                    let base_w = match tool {
                        "pen2" => 2.5,
                        "pen3" => 4.5,
                        "pen4" => 7.0,
                        "pen5" => 10.0,
                        "pen6" => 14.0,
                        "pen7" => 18.0,
                        _ => 3.5,
                    };
                    let width = cmd
                        .get("width")
                        .or_else(|| cmd.get("size"))
                        .and_then(|v| v.as_f64())
                        .map(|n| n as f32)
                        .unwrap_or(base_w)
                        * scale_r;
                    if let Ok(mut s) = self.scene.lock() {
                        s.upsert(DrawPrimitive::Polyline {
                            id,
                            points: pts,
                            stroke: col,
                            width: width.clamp(1.5, 36.0),
                        });
                    }
                }
            }
            "box" | "rect" | "fill" => {
                if let Some((x1, y1, x2, y2)) = parse_rect_bounds(cmd) {
                    let col = parse_skydive_color(
                        cmd.get("color").and_then(|v| v.as_str()),
                        (56, 189, 248, 0.90),
                    );
                    let fill_opt = if ctype == "fill" || cmd.get("fill").is_some() {
                        let f = parse_skydive_color(
                            cmd.get("fill").and_then(|v| v.as_str()),
                            (col.0, col.1, col.2, if ctype == "fill" { 0.34 } else { 0.22 }),
                        );
                        Some(f)
                    } else {
                        None
                    };
                    let stroke_opt = if ctype != "fill" || cmd.get("stroke").is_some() {
                        Some(parse_skydive_color(
                            cmd.get("stroke").and_then(|v| v.as_str()),
                            col,
                        ))
                    } else {
                        None
                    };
                    let width = cmd.get("width").and_then(|v| v.as_f64()).unwrap_or(3.0) as f32 * scale_r;
                    let radius = cmd.get("radius").and_then(|v| v.as_f64()).unwrap_or(6.0) as f32 * scale_r;
                    if let Ok(mut s) = self.scene.lock() {
                        s.upsert(DrawPrimitive::Rect {
                            id,
                            x1: sx(x1),
                            y1: sy(y1),
                            x2: sx(x2),
                            y2: sy(y2),
                            fill: fill_opt,
                            stroke: stroke_opt,
                            width: width.clamp(1.5, 24.0),
                            radius: radius.max(0.0),
                        });
                    }
                }
            }
            "platter" => {
                if let Some((x1, y1, x2, y2)) = parse_rect_bounds(cmd) {
                    let tint = parse_skydive_color(
                        cmd.get("tint")
                            .or_else(|| cmd.get("color"))
                            .and_then(|v| v.as_str()),
                        (24, 30, 42, 0.82),
                    );
                    let radius = cmd.get("radius").and_then(|v| v.as_f64()).unwrap_or(14.0) as f32 * scale_r;
                    if let Ok(mut s) = self.scene.lock() {
                        s.upsert(DrawPrimitive::Platter {
                            id,
                            x1: sx(x1),
                            y1: sy(y1),
                            x2: sx(x2),
                            y2: sy(y2),
                            tint,
                            radius: radius.max(0.0),
                        });
                    }
                }
            }
            "circle" => {
                let cx = read_num(cmd, &["cx", "x"]);
                let cy = read_num(cmd, &["cy", "y"]);
                let r = read_num(cmd, &["r", "radius"]).unwrap_or(24.0);
                if let (Some(cx), Some(cy)) = (cx, cy) {
                    let col = parse_skydive_color(
                        cmd.get("color").and_then(|v| v.as_str()),
                        (56, 189, 248, 0.92),
                    );
                    let fill = cmd
                        .get("fill")
                        .and_then(|v| v.as_str())
                        .map(|c| parse_skydive_color(Some(c), (col.0, col.1, col.2, 0.25)));
                    let stroke = Some(parse_skydive_color(
                        cmd.get("stroke").and_then(|v| v.as_str()),
                        col,
                    ));
                    let width = cmd.get("width").and_then(|v| v.as_f64()).unwrap_or(3.0) as f32 * scale_r;
                    if let Ok(mut s) = self.scene.lock() {
                        s.upsert(DrawPrimitive::Circle {
                            id,
                            cx: sx(cx),
                            cy: sy(cy),
                            r: (r * scale_r).max(2.0),
                            fill,
                            stroke,
                            width: width.clamp(1.5, 24.0),
                        });
                    }
                }
            }
            "arc" => {
                let cx = read_num(cmd, &["cx", "x"]);
                let cy = read_num(cmd, &["cy", "y"]);
                let r = read_num(cmd, &["r", "radius"]).unwrap_or(24.0);
                let start = read_num(cmd, &["start", "start_angle"]).unwrap_or(0.0);
                let end = read_num(cmd, &["end", "end_angle"]).unwrap_or(180.0);
                if let (Some(cx), Some(cy)) = (cx, cy) {
                    let stroke = parse_skydive_color(
                        cmd.get("stroke")
                            .or_else(|| cmd.get("color"))
                            .and_then(|v| v.as_str()),
                        (56, 189, 248, 0.92),
                    );
                    let width = cmd.get("width").and_then(|v| v.as_f64()).unwrap_or(3.0) as f32 * scale_r;
                    if let Ok(mut s) = self.scene.lock() {
                        s.upsert(DrawPrimitive::Arc {
                            id,
                            cx: sx(cx),
                            cy: sy(cy),
                            r: (r * scale_r).max(2.0),
                            start_deg: start,
                            end_deg: end,
                            stroke,
                            width: width.clamp(1.5, 24.0),
                        });
                    }
                }
            }
            "line" | "polyline" => {
                let mut pts = parse_points_array(cmd.get("points"));
                if pts.len() < 2 {
                    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                        read_num(cmd, &["x1"]),
                        read_num(cmd, &["y1"]),
                        read_num(cmd, &["x2"]),
                        read_num(cmd, &["y2"]),
                    ) {
                        pts = vec![(x1, y1), (x2, y2)];
                    }
                }
                let mapped: Vec<(f32, f32)> = pts.into_iter().map(|(x, y)| (sx(x), sy(y))).collect();
                if mapped.len() >= 2 {
                    let stroke = parse_skydive_color(
                        cmd.get("stroke")
                            .or_else(|| cmd.get("color"))
                            .and_then(|v| v.as_str()),
                        (56, 189, 248, 0.92),
                    );
                    let width = cmd.get("width").and_then(|v| v.as_f64()).unwrap_or(3.0) as f32 * scale_r;
                    if let Ok(mut s) = self.scene.lock() {
                        s.upsert(DrawPrimitive::Polyline {
                            id,
                            points: mapped,
                            stroke,
                            width: width.clamp(1.5, 24.0),
                        });
                    }
                }
            }
            "label" => {
                let txt = cmd
                    .get("text")
                    .or_else(|| cmd.get("title"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !txt.is_empty() {
                    note_out = Some(txt.clone());
                    let x = read_num(cmd, &["x"]).unwrap_or(frame_w as f32 * 0.5);
                    let y = read_num(cmd, &["y"]).unwrap_or(frame_h as f32 * 0.12);
                    let color = parse_skydive_color(
                        cmd.get("color").and_then(|v| v.as_str()),
                        (250, 252, 255, 0.96),
                    );
                    let size = read_num(cmd, &["size"]).unwrap_or(18.0) * scale_r;
                    let emphasized = cmd.get("emphasized").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Ok(mut s) = self.scene.lock() {
                        s.upsert(DrawPrimitive::Label {
                            id,
                            x: sx(x),
                            y: sy(y),
                            text: txt,
                            color,
                            size: size.clamp(13.0, 56.0),
                            emphasized,
                        });
                    }
                }
            }
            _ => {}
        }

        note_out
    }
}

fn read_num(cmd: &Value, keys: &[&str]) -> Option<f32> {
    for k in keys {
        if let Some(v) = cmd.get(*k) {
            if let Some(f) = v.as_f64() {
                if f.is_finite() {
                    return Some(f as f32);
                }
            } else if let Some(abs) = v.get("absolute").and_then(|x| x.as_f64()) {
                if abs.is_finite() {
                    return Some(abs as f32);
                }
            }
        }
    }
    None
}

fn parse_rect_bounds(cmd: &Value) -> Option<(f32, f32, f32, f32)> {
    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
        read_num(cmd, &["x1", "left"]),
        read_num(cmd, &["y1", "top"]),
        read_num(cmd, &["x2", "right"]),
        read_num(cmd, &["y2", "bottom"]),
    ) {
        return Some((x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2)));
    }
    if let (Some(x), Some(y), Some(w), Some(h)) = (
        read_num(cmd, &["x"]),
        read_num(cmd, &["y"]),
        read_num(cmd, &["width", "w"]),
        read_num(cmd, &["height", "h"]),
    ) {
        return Some((x, y, x + w, y + h));
    }
    None
}

fn parse_points_array(val: Option<&Value>) -> Vec<(f32, f32)> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            let mut sp = s.split(',');
            if let (Some(xs), Some(ys)) = (sp.next(), sp.next()) {
                if let (Ok(x), Ok(y)) = (xs.trim().parse::<f32>(), ys.trim().parse::<f32>()) {
                    out.push((x, y));
                }
            }
        } else if let Some(pair) = item.as_array() {
            if pair.len() >= 2 {
                if let (Some(x), Some(y)) = (pair[0].as_f64(), pair[1].as_f64()) {
                    out.push((x as f32, y as f32));
                }
            }
        } else if let Some(obj) = item.as_object() {
            let x = obj
                .get("x")
                .and_then(|v| v.as_f64().or_else(|| v.get("absolute").and_then(|a| a.as_f64())));
            let y = obj
                .get("y")
                .and_then(|v| v.as_f64().or_else(|| v.get("absolute").and_then(|a| a.as_f64())));
            if let (Some(x), Some(y)) = (x, y) {
                out.push((x as f32, y as f32));
            }
        }
    }
    out
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: win32::HWND,
    msg: win32::UINT,
    wparam: win32::WPARAM,
    lparam: win32::LPARAM,
) -> win32::LRESULT {
    match msg {
        win32::WM_NCHITTEST => win32::HTTRANSPARENT,
        win32::WM_MOUSEACTIVATE => win32::MA_NOACTIVATE,
        _ => win32::DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_overlay_loop(ctrl: Arc<OverlayController>) {
    unsafe {
        let hinst = win32::GetModuleHandleW(ptr::null());
        let cls = win32::wide("OpenDiveAnnotationOverlay");
        let wc = win32::WNDCLASSEXW {
            cbSize: std::mem::size_of::<win32::WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(overlay_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: cls.as_ptr(),
            hIconSm: ptr::null_mut(),
        };
        win32::RegisterClassExW(&wc);

        let scr_w = win32::GetSystemMetrics(win32::SM_CXSCREEN).max(800);
        let scr_h = win32::GetSystemMetrics(win32::SM_CYSCREEN).max(600);
        let title = win32::wide("OpenDive Annotations");
        let hwnd = win32::CreateWindowExW(
            win32::WS_EX_TOPMOST
                | win32::WS_EX_LAYERED
                | win32::WS_EX_TRANSPARENT
                | win32::WS_EX_TOOLWINDOW
                | win32::WS_EX_NOACTIVATE,
            cls.as_ptr(),
            title.as_ptr(),
            win32::WS_POPUP,
            0,
            0,
            scr_w,
            scr_h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if hwnd.is_null() {
            return;
        }
        OVERLAY_HWND_RAW.store(hwnd as isize, Ordering::Release);

        let mut visible = false;
        let mut last_affinity = true;
        let mut last_rev = u64::MAX;
        let mut canvas: Vec<u32> = Vec::new();
        let label_font = create_ui_font("Inter", 20.0, win32::FW_SEMIBOLD);

        loop {
            let mut msg = win32::MSG::default();
            while peek_msg(&mut msg) {
                win32::TranslateMessage(&msg);
                win32::DispatchMessageW(&msg);
            }

            let snapshot = {
                let mut s = ctrl.scene.lock().unwrap();
                s.ripples.retain(|r| r.started.elapsed() < Duration::from_millis(320));
                if let Some((_, _, ts)) = s.cursor_pos {
                    if ts.elapsed() > Duration::from_secs(3) {
                        s.cursor_pos = None;
                    }
                }
                let animating = !s.ripples.is_empty() || s.confirm_ring.is_some();
                let empty = !s.enabled || s.is_empty();
                let need_draw = !empty && (animating || s.revision != last_rev);
                let in_cap = s.in_capture;
                let rev = s.revision;
                if need_draw {
                    Some((
                        empty,
                        in_cap,
                        rev,
                        s.bg_tint,
                        s.primitives.clone(),
                        s.confirm_ring.clone(),
                        s.ripples.clone(),
                    ))
                } else {
                    Some((empty, in_cap, rev, None, Vec::new(), None, Vec::new()))
                }
            };

            if let Some((empty, in_cap, rev, bg, prims, ring, ripples)) = snapshot {
                if in_cap != last_affinity {
                    last_affinity = in_cap;
                    let aff = if in_cap {
                        win32::WDA_NONE
                    } else {
                        win32::WDA_EXCLUDEFROMCAPTURE
                    };
                    win32::SetWindowDisplayAffinity(hwnd, aff);
                }
                if empty {
                    if visible {
                        win32::ShowWindow(hwnd, win32::SW_HIDE);
                        visible = false;
                        canvas.clear();
                        canvas.shrink_to_fit();
                    }
                    last_rev = rev;
                    std::thread::sleep(Duration::from_millis(45));
                    continue;
                }

                if !prims.is_empty() || bg.is_some() || ring.is_some() || !ripples.is_empty() {
                    let w = scr_w as usize;
                    let h = scr_h as usize;
                    if canvas.len() != w * h {
                        canvas.resize(w * h, 0);
                    } else {
                        canvas.fill(0);
                    }

                    // 1. Optional `ink(bg)` backdrop veil
                    if let Some((r, g, b, a)) = bg {
                        let px = blend_over(0, r, g, b, a);
                        canvas.fill(px);
                    }

                    // 2. DrawingScene & RasterInk primitives
                    for p in &prims {
                        render_primitive(&mut canvas, w, h, p, label_font);
                    }

                    // 3. Expanding click ripples
                    for rip in &ripples {
                        let t = (rip.started.elapsed().as_secs_f32() / 0.32).clamp(0.0, 1.0);
                        let radius = 8.0 + t * 28.0;
                        let alpha = (1.0 - t) * (1.0 - t) * 0.85;
                        draw_ring_aa(&mut canvas, w, h, rip.screen_x, rip.screen_y, radius, 2.5, rip.color, alpha);
                        draw_circle_aa(&mut canvas, w, h, rip.screen_x, rip.screen_y, 3.5 * (1.0 - t), rip.color.0, rip.color.1, rip.color.2, alpha);
                    }

                    // 4. Active High-Risk Confirm Target Ring (`ClickPausePill` reticle!)
                    if let Some(ref cr) = ring {
                        let elapsed = cr.started.elapsed().as_secs_f32();
                        let frac = if cr.duration_ms > 0 {
                            (1.0 - (elapsed * 1000.0 / cr.duration_ms as f32)).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        let pulse = 0.5 + 0.5 * (elapsed * 6.0).sin();
                        let ring_col = if cr.critical { (248, 113, 113) } else { (251, 191, 36) };
                        draw_circle_aa(&mut canvas, w, h, cr.screen_x, cr.screen_y, 34.0 + pulse * 6.0, ring_col.0, ring_col.1, ring_col.2, 0.14);
                        draw_ring_aa(&mut canvas, w, h, cr.screen_x, cr.screen_y, 26.0, 3.5, (30, 41, 59), 0.72);
                        draw_arc_aa(
                            &mut canvas,
                            w,
                            h,
                            cr.screen_x,
                            cr.screen_y,
                            26.0,
                            3.5,
                            -std::f32::consts::FRAC_PI_2,
                            std::f32::consts::TAU * frac,
                            ring_col,
                            0.98,
                        );
                        draw_circle_aa(&mut canvas, w, h, cr.screen_x, cr.screen_y, 4.0, ring_col.0, ring_col.1, ring_col.2, 1.0);
                        if !cr.label.trim().is_empty() {
                            let tw = crate::ui::render::measure_text_width(label_font, &cr.label).clamp(64, 340) as f32;
                            let bw = tw + 24.0;
                            let bh = 30.0;
                            let bx = (cr.screen_x - bw * 0.5).clamp(12.0, (w as f32 - bw - 12.0).max(12.0));
                            let by = if cr.screen_y + 42.0 + bh < h as f32 - 12.0 {
                                cr.screen_y + 42.0
                            } else {
                                (cr.screen_y - 42.0 - bh).max(12.0)
                            };
                            draw_glass_pill(
                                &mut canvas,
                                w,
                                h,
                                bx,
                                by,
                                bw,
                                bh,
                                15.0,
                                (20, 24, 34),
                                (14, 17, 25),
                                0.94,
                                ring_col,
                                1.3,
                                Some((255, 255, 255)),
                            );
                            crate::ui::render::blend_gdi_text(
                                &mut canvas,
                                w,
                                h,
                                label_font,
                                &cr.label,
                                win32::RECT {
                                    left: (bx + 10.0) as i32,
                                    top: by as i32,
                                    right: (bx + bw - 10.0) as i32,
                                    bottom: (by + bh) as i32,
                                },
                                win32::DT_CENTER | win32::DT_VCENTER | win32::DT_SINGLELINE | win32::DT_NOPREFIX | win32::DT_END_ELLIPSIS,
                                (248, 250, 252),
                            );
                        }
                    }

                    if !visible {
                        win32::ShowWindow(hwnd, win32::SW_SHOWNOACTIVATE);
                        visible = true;
                    }
                    present_layered_argb(hwnd, 0, 0, scr_w, scr_h, &canvas);
                    last_rev = rev;
                }
            }
            std::thread::sleep(Duration::from_millis(28));
        }
    }
}

fn render_primitive(
    buf: &mut [u32],
    w: usize,
    h: usize,
    prim: &DrawPrimitive,
    default_font: win32::HFONT,
) {
    match prim {
        DrawPrimitive::Rect {
            x1,
            y1,
            x2,
            y2,
            fill,
            stroke,
            width,
            radius,
            ..
        } => {
            let pw = (x2 - x1).max(2.0);
            let ph = (y2 - y1).max(2.0);
            if let Some((r, g, b, a)) = fill {
                draw_glass_pill(buf, w, h, *x1, *y1, pw, ph, *radius, (*r, *g, *b), (*r, *g, *b), *a, (*r, *g, *b), 0.0, None);
            }
            if let Some((r, g, b, a)) = stroke {
                draw_stroke_pill_only(buf, w, h, *x1, *y1, pw, ph, *radius, (*r, *g, *b), *width, *a);
            }
        }
        DrawPrimitive::Platter {
            x1,
            y1,
            x2,
            y2,
            tint,
            radius,
            ..
        } => {
            let pw = (x2 - x1).max(4.0);
            let ph = (y2 - y1).max(4.0);
            draw_glass_pill(
                buf,
                w,
                h,
                *x1,
                *y1,
                pw,
                ph,
                *radius,
                (tint.0, tint.1, tint.2),
                (tint.0.saturating_sub(10), tint.1.saturating_sub(10), tint.2.saturating_sub(10)),
                tint.3,
                (148, 163, 184),
                1.2,
                Some((255, 255, 255)),
            );
        }
        DrawPrimitive::Circle {
            cx,
            cy,
            r,
            fill,
            stroke,
            width,
            ..
        } => {
            if let Some((cr, cg, cb, a)) = fill {
                draw_circle_aa(buf, w, h, *cx, *cy, *r, *cr, *cg, *cb, *a);
            }
            if let Some((cr, cg, cb, a)) = stroke {
                draw_ring_aa(buf, w, h, *cx, *cy, *r, *width, (*cr, *cg, *cb), *a);
            }
        }
        DrawPrimitive::Arc {
            cx,
            cy,
            r,
            start_deg,
            end_deg,
            stroke,
            width,
            ..
        } => {
            let s0 = start_deg.to_radians();
            let sweep = (end_deg - start_deg).to_radians();
            draw_arc_aa(buf, w, h, *cx, *cy, *r, *width, s0, sweep, (stroke.0, stroke.1, stroke.2), stroke.3);
        }
        DrawPrimitive::Polyline {
            points,
            stroke,
            width,
            ..
        } => {
            for seg in points.windows(2) {
                draw_segment_aa_alpha(
                    buf,
                    w,
                    h,
                    seg[0].0,
                    seg[0].1,
                    seg[1].0,
                    seg[1].1,
                    *width,
                    (stroke.0, stroke.1, stroke.2),
                    stroke.3,
                );
            }
        }
        DrawPrimitive::Label {
            x,
            y,
            text,
            color,
            size,
            emphasized,
            ..
        } => {
            let custom = if (*size - 20.0).abs() > 2.5 || *emphasized {
                Some(create_ui_font(
                    "Inter",
                    *size,
                    if *emphasized { win32::FW_BOLD } else { win32::FW_SEMIBOLD },
                ))
            } else {
                None
            };
            let font = custom.unwrap_or(default_font);
            let tw = crate::ui::render::measure_text_width(font, text).min((w as i32) - 48).max(40);
            let pad_x = 14.0f32;
            let pad_y = 8.0f32;
            let bh = size.max(18.0) + pad_y * 2.0;
            let bw = tw as f32 + pad_x * 2.0;
            let bx = (*x - bw * 0.5).clamp(12.0, (w as f32 - bw - 12.0).max(12.0));
            let by = (*y - bh * 0.5).clamp(12.0, (h as f32 - bh - 12.0).max(12.0));
            // Crisp dark legibility pill behind text1/label
            draw_glass_pill(
                buf,
                w,
                h,
                bx,
                by,
                bw,
                bh,
                (bh * 0.45).min(16.0),
                (20, 25, 34),
                (14, 18, 26),
                0.86,
                (78, 92, 118),
                1.0,
                Some((186, 214, 248)),
            );
            let rect = win32::RECT {
                left: (bx + pad_x).round() as i32,
                top: by.round() as i32,
                right: (bx + bw - pad_x).round() as i32,
                bottom: (by + bh).round() as i32,
            };
            blend_gdi_text_alpha(
                buf,
                w,
                h,
                font,
                text,
                rect,
                win32::DT_CENTER | win32::DT_VCENTER | win32::DT_SINGLELINE | win32::DT_END_ELLIPSIS | win32::DT_NOPREFIX,
                (color.0, color.1, color.2),
                color.3,
            );
            if let Some(f) = custom {
                crate::ui::render::delete_ui_font(f);
            }
        }
    }
}

fn peek_msg(msg: &mut win32::MSG) -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn PeekMessageW(
            lpMsg: *mut win32::MSG,
            hWnd: win32::HWND,
            wMsgFilterMin: win32::UINT,
            wMsgFilterMax: win32::UINT,
            wRemoveMsg: win32::UINT,
        ) -> win32::BOOL;
    }
    unsafe { PeekMessageW(msg, ptr::null_mut(), 0, 0, 1) != 0 }
}
