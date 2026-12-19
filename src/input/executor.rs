//! Full Skydive `computer.commands` Win32 desktop & targeted-window executor engine.
//! Supports: move, click, double_click, right_click, middle_click, drag, scroll,
//! press, hold, hotkey, release, text (full UTF-16 Unicode incl. CJK/emoji),
//! sleep, wait, inspect, confirm, confirm.cancel, stop/hangup/task.finish, and
//! ink/label/drawing annotations.

use crate::input::keymap::{hit_child, is_extended_vk, map_vk, send_inputs};
use crate::input::protocol::{
    extract_str_list, now_ntp_ms, parse_point, read_i32_any, resolve_coord, ExecOutcome,
};
use crate::platform::win32;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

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
    held_buttons: HashSet<String>,
    pub force_keyframe: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    #[cfg(test)]
    dry_run: bool,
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
            held_buttons: HashSet::new(),
            force_keyframe,
            cancel_flag,
            #[cfg(test)]
            dry_run: false,
        }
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

    pub fn execute(&mut self, cmd: &Value) -> ExecOutcome {
        if self.cancel_flag.load(Ordering::Relaxed) {
            return ExecOutcome {
                status: "interrupted",
                summary: "interrupted".to_string(),
                finish: false,
                ui_note: None,
                code: None,
                output: None,
            };
        }

        let raw_type = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ctype = raw_type.strip_prefix("computer.").unwrap_or(raw_type);

        match ctype {
            "move" => {
                let (nx, ny) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                self.do_move(nx, ny);
                ExecOutcome::ok(format!("move({},{})", self.cur_x, self.cur_y))
            }
            "click" | "double_click" | "right_click" | "middle_click" => {
                if cmd.get("x").is_some() && cmd.get("y").is_some() {
                    let (nx, ny) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                    self.do_move_instant(nx, ny);
                }
                let btn = match ctype {
                    "right_click" => "right",
                    "middle_click" => "middle",
                    _ => cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left"),
                };
                let count = if ctype == "double_click" {
                    2
                } else {
                    cmd.get("count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1)
                        .clamp(1, 5) as u32
                };
                let mods = extract_str_list(cmd.get("modifiers"));
                let mod_vks: Vec<u16> = mods.iter().filter_map(|m| map_vk(m)).collect();
                for &vk in &mod_vks {
                    self.send_vk(vk, false);
                }
                self.do_click(btn, count);
                for &vk in mod_vks.iter().rev() {
                    self.send_vk(vk, true);
                }
                ExecOutcome::ok(format!(
                    "click({}x{}@{},{})",
                    btn, count, self.cur_x, self.cur_y
                ))
            }
            "drag" => {
                let btn = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left");
                let path = self.resolve_drag_points(cmd);
                if path.len() >= 2 {
                    self.do_drag(&path, btn);
                    let last = *path.last().unwrap();
                    return ExecOutcome::ok(format!(
                        "drag({:?}->({},{}))",
                        path[0], last.0, last.1
                    ));
                }
                // Official Skydive stateful drag: `drag` with no coordinates presses & holds the
                // mouse button at the current pointer position; subsequent `move` commands drag
                // smoothly and `release` lifts the button.
                if !self.held_buttons.contains(btn) {
                    self.send_mouse_btn(btn, true);
                    self.held_buttons.insert(btn.to_string());
                }
                ExecOutcome::ok(format!("drag_hold({})", btn))
            }
            "scroll" => {
                if cmd.get("x").is_some() && cmd.get("y").is_some() {
                    let (nx, ny) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                    self.do_move_instant(nx, ny);
                }
                // Official Skydive convention: positive DY scrolls up; positive DX scrolls right.
                let dx = read_i32_any(cmd, &["dx", "delta_x", "scroll_x"]).unwrap_or(0);
                let dy = read_i32_any(cmd, &["dy", "delta_y", "scroll_y"]).unwrap_or(0);
                self.do_scroll(dx, dy);
                ExecOutcome::ok(format!("scroll(dx={},dy={})", dx, dy))
            }
            "text" | "type" => {
                let txt = cmd.get("text").and_then(|v| v.as_str()).unwrap_or("");
                self.do_text(txt);
                let preview: String = txt.chars().take(24).collect();
                ExecOutcome::ok(format!("text({:?})", preview))
            }
            "press" | "key" => {
                if let Some(keys) = cmd.get("keys").and_then(|v| v.as_array()) {
                    let list: Vec<String> = keys
                        .iter()
                        .filter_map(|k| k.as_str().map(|s| s.to_string()))
                        .collect();
                    self.do_hotkey(&list);
                    return ExecOutcome::ok(format!("hotkey({:?})", list));
                }
                let key = cmd
                    .get("key")
                    .or_else(|| cmd.get("character"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mods = extract_str_list(cmd.get("modifiers"));
                if mods.is_empty() {
                    self.do_press_key(key);
                } else {
                    let mut combo = mods;
                    combo.push(key.to_string());
                    self.do_hotkey(&combo);
                }
                ExecOutcome::ok(format!("press({})", key))
            }
            "hotkey" | "keys" => {
                let list = extract_str_list(cmd.get("keys"));
                self.do_hotkey(&list);
                ExecOutcome::ok(format!("hotkey({:?})", list))
            }
            "hold" => {
                // Official Skydive semantics (verified in Skydive.exe):
                // `hold` keeps the key or mouse button pressed until a subsequent `release`
                // command clears holds. Only if an explicit `ms`/`duration_ms` is present do we
                // auto-release after sleeping.
                let explicit_ms = read_i32_any(cmd, &["ms", "duration_ms"]);

                if let Some(keys) = cmd.get("keys").and_then(|v| v.as_array()) {
                    let names: Vec<String> = keys
                        .iter()
                        .filter_map(|k| k.as_str().map(|s| s.to_string()))
                        .collect();
                    let vks: Vec<u16> = names.iter().filter_map(|k| map_vk(k)).collect();
                    for &vk in &vks {
                        if self.held_keys.insert(vk) {
                            self.send_vk(vk, false);
                        }
                    }
                    if let Some(ms_raw) = explicit_ms {
                        let ms = ms_raw.clamp(20, 5000) as u64;
                        self.cancellable_sleep(ms);
                        for &vk in vks.iter().rev() {
                            if self.held_keys.remove(&vk) {
                                self.send_vk(vk, true);
                            }
                        }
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
                    if self.held_keys.insert(vk) {
                        self.send_vk(vk, false);
                    }
                    if let Some(ms_raw) = explicit_ms {
                        let ms = ms_raw.clamp(20, 5000) as u64;
                        self.cancellable_sleep(ms);
                        if self.held_keys.remove(&vk) {
                            self.send_vk(vk, true);
                        }
                        return ExecOutcome::ok(format!("hold({} {}ms)", key, ms));
                    }
                    return ExecOutcome::ok(format!("hold({})", key));
                }

                if cmd.get("x").is_some() && cmd.get("y").is_some() {
                    let (nx, ny) = self.resolve_xy(cmd, self.cur_x, self.cur_y);
                    self.do_move_instant(nx, ny);
                }
                let btn = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left");
                if self.held_buttons.insert(btn.to_string()) {
                    self.send_mouse_btn(btn, true);
                }
                if let Some(ms_raw) = explicit_ms {
                    let ms = ms_raw.clamp(20, 5000) as u64;
                    self.cancellable_sleep(ms);
                    if self.held_buttons.remove(btn) {
                        self.send_mouse_btn(btn, false);
                    }
                    return ExecOutcome::ok(format!("hold(btn={} {}ms)", btn, ms));
                }
                ExecOutcome::ok(format!("hold(btn={})", btn))
            }
            "release" => {
                if let Some(key) = cmd
                    .get("key")
                    .or_else(|| cmd.get("character"))
                    .and_then(|v| v.as_str())
                {
                    if let Some(vk) = map_vk(key) {
                        self.held_keys.remove(&vk);
                        self.send_vk(vk, true);
                    }
                    return ExecOutcome::ok(format!("release({})", key));
                }
                if let Some(btn) = cmd.get("button").and_then(|v| v.as_str()) {
                    self.held_buttons.remove(btn);
                    self.send_mouse_btn(btn, false);
                    return ExecOutcome::ok(format!("release(btn={})", btn));
                }
                self.release_all();
                ExecOutcome::ok("release_all()".to_string())
            }
            "sleep" => {
                let ms = read_i32_any(cmd, &["ms", "duration_ms"])
                    .unwrap_or(300)
                    .clamp(20, 4000) as u64;
                self.cancellable_sleep(ms);
                ExecOutcome::ok(format!("sleep({}ms)", ms))
            }
            "wait" => {
                let ms = if let Some(ts) = cmd.get("timestamp").and_then(|v| v.as_i64()) {
                    (ts - now_ntp_ms()).clamp(20, 4000) as u64
                } else {
                    read_i32_any(cmd, &["ms", "duration_ms"])
                        .unwrap_or(300)
                        .clamp(20, 4000) as u64
                };
                self.cancellable_sleep(ms);
                ExecOutcome::ok(format!("wait({}ms)", ms))
            }
            "inspect" => {
                self.force_keyframe.store(true, Ordering::SeqCst);
                ExecOutcome::ok("inspect(keyframe)".to_string())
            }
            "confirm" => {
                // Official Skydive ClickPacing review command (verified in Skydive.exe):
                // pauses for the optional review interval and MUST return
                // `"output": {"review": "elapsed"}` (or `"continued"`) in command.results.
                if let Some(ms_raw) = read_i32_any(cmd, &["ms", "duration_ms"]) {
                    let ms = ms_raw.clamp(0, 4000) as u64;
                    if ms > 0 {
                        self.cancellable_sleep(ms);
                    }
                }
                let msg = cmd
                    .get("title")
                    .or_else(|| cmd.get("message"))
                    .or_else(|| cmd.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Review elapsed");
                ExecOutcome {
                    status: "succeeded",
                    summary: format!("confirm({:?})", msg),
                    finish: false,
                    ui_note: Some(msg.to_string()),
                    code: None,
                    output: Some(json!({ "review": "elapsed" })),
                }
            }
            "confirm.cancel" => ExecOutcome::ok("confirm.cancel".to_string()),
            "stop" | "hangup" | "task.finish" | "done" => {
                self.release_all();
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
                output: Some(json!({ "canvases": [] })),
            },
            "ink" | "label" | "box" | "rect" | "line" | "platter" | "circle" | "arc"
            | "polyline" | "fill" | "canvas" | "annotations.clear" => {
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

    pub fn release_all(&mut self) {
        let keys: Vec<u16> = self.held_keys.drain().collect();
        for vk in keys {
            self.send_vk(vk, true);
        }
        let btns: Vec<String> = self.held_buttons.drain().collect();
        for b in btns {
            self.send_mouse_btn(&b, false);
        }
    }

    fn cancellable_sleep(&self, ms: u64) {
        let mut rem = ms;
        while rem > 0 && !self.cancel_flag.load(Ordering::Relaxed) {
            let slice = rem.min(25);
            std::thread::sleep(Duration::from_millis(slice));
            rem -= slice;
        }
    }

    fn resolve_xy(&self, cmd: &Value, def_x: i32, def_y: i32) -> (i32, i32) {
        let nx = resolve_coord(cmd.get("x"), def_x);
        let ny = resolve_coord(cmd.get("y"), def_y);
        (nx.clamp(0, self.frame_w - 1), ny.clamp(0, self.frame_h - 1))
    }

    fn resolve_drag_points(&self, cmd: &Value) -> Vec<(i32, i32)> {
        let mut pts = Vec::new();
        if let Some(arr) = cmd.get("points").and_then(|v| v.as_array()) {
            for p in arr {
                if let Some(xy) = parse_point(p) {
                    pts.push(xy);
                }
            }
        }
        if pts.is_empty() {
            if let (Some(f), Some(t)) = (
                cmd.get("from").and_then(parse_point),
                cmd.get("to").and_then(parse_point),
            ) {
                pts.push(f);
                pts.push(t);
            } else if cmd.get("x").is_some() && cmd.get("y").is_some() {
                pts.push((self.cur_x, self.cur_y));
                pts.push(self.resolve_xy(cmd, self.cur_x, self.cur_y));
            }
        }
        pts
    }

    fn do_move(&mut self, fx: i32, fy: i32) {
        let nx = fx.clamp(0, self.frame_w - 1);
        let ny = fy.clamp(0, self.frame_h - 1);
        if !self.held_buttons.is_empty() && (nx != self.cur_x || ny != self.cur_y) {
            // Smoothly interpolate pointer moves while a mouse button is held (official Skydive drag).
            let (x0, y0) = (self.cur_x, self.cur_y);
            let steps = 10;
            for s in 1..=steps {
                if self.cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let t = s as f64 / steps as f64;
                let ix = (x0 as f64 + (nx - x0) as f64 * t).round() as i32;
                let iy = (y0 as f64 + (ny - y0) as f64 * t).round() as i32;
                self.do_move_instant(ix, iy);
                #[cfg(not(test))]
                std::thread::sleep(Duration::from_millis(8));
            }
            return;
        }
        self.do_move_instant(nx, ny);
    }

    fn do_move_instant(&mut self, fx: i32, fy: i32) {
        let nx = fx.clamp(0, self.frame_w - 1);
        let ny = fy.clamp(0, self.frame_h - 1);
        self.cur_x = nx;
        self.cur_y = ny;

        #[cfg(test)]
        if self.dry_run {
            return;
        }

        if let Some(hwnd) = self.target_hwnd {
            let (ch, lx, ly) = hit_child(hwnd, nx, ny);
            let lp = (((ly & 0xFFFF) << 16) | (lx & 0xFFFF)) as win32::LPARAM;
            unsafe {
                win32::PostMessageW(ch, win32::WM_MOUSEMOVE, 0, lp);
            }
        } else {
            let (sx, sy) = self.frame_to_screen(nx, ny);
            unsafe {
                let _ = win32::SetCursorPos(sx, sy);
            }
        }
    }

    fn do_click(&mut self, button: &str, count: u32) {
        for _ in 0..count {
            self.send_mouse_btn(button, true);
            std::thread::sleep(Duration::from_millis(35));
            self.send_mouse_btn(button, false);
            std::thread::sleep(Duration::from_millis(45));
        }
    }

    fn do_drag(&mut self, pts: &[(i32, i32)], button: &str) {
        let (sx, sy) = pts[0];
        self.do_move_instant(sx, sy);
        std::thread::sleep(Duration::from_millis(30));
        self.send_mouse_btn(button, true);
        self.held_buttons.insert(button.to_string());
        for win in pts.windows(2) {
            let (x0, y0) = win[0];
            let (x1, y1) = win[1];
            let steps = 10;
            for s in 1..=steps {
                if self.cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let t = s as f64 / steps as f64;
                let ix = (x0 as f64 + (x1 - x0) as f64 * t).round() as i32;
                let iy = (y0 as f64 + (y1 - y0) as f64 * t).round() as i32;
                self.do_move_instant(ix, iy);
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        std::thread::sleep(Duration::from_millis(25));
        self.send_mouse_btn(button, false);
        self.held_buttons.remove(button);
    }

    fn do_scroll(&self, dx: i32, dy: i32) {
        if let Some(hwnd) = self.target_hwnd {
            let (ch, lx, ly) = hit_child(hwnd, self.cur_x, self.cur_y);
            let lp = (((ly & 0xFFFF) << 16) | (lx & 0xFFFF)) as win32::LPARAM;
            if dy != 0 {
                let wp = (((dy as i16 as u16) as usize) << 16) as win32::WPARAM;
                unsafe {
                    win32::PostMessageW(ch, 0x020A, wp, lp); // WM_MOUSEWHEEL
                }
            }
            if dx != 0 {
                let wp = (((dx as i16 as u16) as usize) << 16) as win32::WPARAM;
                unsafe {
                    win32::PostMessageW(ch, 0x020E, wp, lp); // WM_MOUSEHWHEEL
                }
            }
            return;
        }
        if dy != 0 {
            send_inputs(&[win32::INPUT {
                r#type: win32::INPUT_MOUSE,
                u: win32::INPUT_UNION {
                    mi: win32::MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dy as win32::DWORD,
                        dwFlags: win32::MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }]);
        }
        if dx != 0 {
            send_inputs(&[win32::INPUT {
                r#type: win32::INPUT_MOUSE,
                u: win32::INPUT_UNION {
                    mi: win32::MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dx as win32::DWORD,
                        dwFlags: win32::MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }]);
        }
    }

    fn send_mouse_btn(&mut self, button: &str, down: bool) {
        #[cfg(test)]
        if self.dry_run {
            let _ = (button, down);
            return;
        }
        if let Some(hwnd) = self.target_hwnd {
            let (ch, lx, ly) = hit_child(hwnd, self.cur_x, self.cur_y);
            if down {
                self.focused_hwnd = Some(ch);
            }
            let lp = (((ly & 0xFFFF) << 16) | (lx & 0xFFFF)) as win32::LPARAM;
            let (msg, wp) = match (button, down) {
                ("right", true) => (win32::WM_RBUTTONDOWN, 2usize),
                ("right", false) => (win32::WM_RBUTTONUP, 0usize),
                ("middle", true) => (0x0207, 16usize),
                ("middle", false) => (0x0208, 0usize),
                (_, true) => (win32::WM_LBUTTONDOWN, 1usize),
                (_, false) => (win32::WM_LBUTTONUP, 0usize),
            };
            unsafe {
                win32::PostMessageW(ch, msg, wp, lp);
            }
            return;
        }
        let flag = match (button, down) {
            ("right", true) => win32::MOUSEEVENTF_RIGHTDOWN,
            ("right", false) => win32::MOUSEEVENTF_RIGHTUP,
            ("middle", true) => win32::MOUSEEVENTF_MIDDLEDOWN,
            ("middle", false) => win32::MOUSEEVENTF_MIDDLEUP,
            (_, true) => win32::MOUSEEVENTF_LEFTDOWN,
            (_, false) => win32::MOUSEEVENTF_LEFTUP,
        };
        send_inputs(&[win32::INPUT {
            r#type: win32::INPUT_MOUSE,
            u: win32::INPUT_UNION {
                mi: win32::MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flag,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }]);
    }

    fn do_text(&self, text: &str) {
        if let Some(dst) = self.focused_hwnd.or(self.target_hwnd) {
            for unit in text.encode_utf16() {
                if unit == 0x000A {
                    self.send_vk(0x0D, false);
                    self.send_vk(0x0D, true);
                } else {
                    unsafe {
                        win32::PostMessageW(dst, win32::WM_CHAR, unit as usize, 0);
                    }
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            return;
        }
        for unit in text.encode_utf16() {
            if unit == 0x000A {
                self.send_vk(0x0D, false);
                self.send_vk(0x0D, true);
                continue;
            }
            if unit == 0x0009 {
                self.send_vk(0x09, false);
                self.send_vk(0x09, true);
                continue;
            }
            send_inputs(&[
                win32::INPUT {
                    r#type: win32::INPUT_KEYBOARD,
                    u: win32::INPUT_UNION {
                        ki: win32::KEYBDINPUT {
                            wVk: 0,
                            wScan: unit,
                            dwFlags: win32::KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                },
                win32::INPUT {
                    r#type: win32::INPUT_KEYBOARD,
                    u: win32::INPUT_UNION {
                        ki: win32::KEYBDINPUT {
                            wVk: 0,
                            wScan: unit,
                            dwFlags: win32::KEYEVENTF_UNICODE | win32::KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                },
            ]);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn do_press_key(&self, key: &str) {
        if let Some(vk) = map_vk(key) {
            self.send_vk(vk, false);
            std::thread::sleep(Duration::from_millis(15));
            self.send_vk(vk, true);
        } else if key.chars().count() == 1 {
            self.do_text(key);
        }
    }

    fn do_hotkey(&self, keys: &[String]) {
        let vks: Vec<u16> = keys.iter().filter_map(|k| map_vk(k)).collect();
        for &vk in &vks {
            self.send_vk(vk, false);
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(25));
        for &vk in vks.iter().rev() {
            self.send_vk(vk, true);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn send_vk(&self, vk: u16, key_up: bool) {
        #[cfg(test)]
        if self.dry_run {
            let _ = (vk, key_up);
            return;
        }
        if let Some(dst) = self.focused_hwnd.or(self.target_hwnd) {
            let msg = if key_up {
                win32::WM_KEYUP
            } else {
                win32::WM_KEYDOWN
            };
            unsafe {
                win32::PostMessageW(dst, msg, vk as usize, 0);
            }
            return;
        }
        let mut flags = if key_up { win32::KEYEVENTF_KEYUP } else { 0 };
        if is_extended_vk(vk) {
            flags |= win32::KEYEVENTF_EXTENDEDKEY;
        }
        send_inputs(&[win32::INPUT {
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
        }]);
    }
}

impl Drop for CommandExecutor {
    fn drop(&mut self) {
        self.release_all();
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
        assert!(ex.held_keys.contains(&0x11)); // VK_CONTROL remains held!

        let out_press = ex.execute(&json!({ "type": "press", "key": "c" }));
        assert_eq!(out_press.status, "succeeded");
        assert!(ex.held_keys.contains(&0x11)); // Still held after press

        let out_rel = ex.execute(&json!({ "type": "release" }));
        assert_eq!(out_rel.status, "succeeded");
        assert!(ex.held_keys.is_empty());
    }

    #[test]
    fn test_stateful_drag_move_release() {
        let mut ex = new_dry_executor();
        let out_drag = ex.execute(&json!({ "type": "drag", "button": "left" }));
        assert_eq!(out_drag.status, "succeeded");
        assert!(ex.held_buttons.contains("left"));

        let out_move = ex.execute(&json!({ "type": "move", "x": 590, "y": 634 }));
        assert_eq!(out_move.status, "succeeded");
        assert_eq!((ex.cur_x, ex.cur_y), (590, 634));
        assert!(ex.held_buttons.contains("left"));

        let out_rel = ex.execute(&json!({ "type": "release" }));
        assert_eq!(out_rel.status, "succeeded");
        assert!(ex.held_buttons.is_empty());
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
}
