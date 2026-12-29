//! High-performance live screen/window capture + persistent ffmpeg Annex-B H.264 pipeline.

use crate::core::logx;
use crate::media::frame_authority::{FrameAuthority,CaptureView};
use crate::media::source_roi::{Region,RoiAuthority,Request};
use crate::core::recorder::SessionRecorder;
use crate::input::now_ntp_ms;
use crate::net::rtc::RtcPeer;
use crate::platform::win32;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn find_ffmpeg() -> Result<String, String> {
    if let Ok(p) = std::env::var("FFMPEG_PATH") {
        if Path::new(&p).exists() {
            return Ok(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("ffmpeg.exe");
            if sibling.exists() {
                return Ok(sibling.to_string_lossy().to_string());
            }
        }
    }
    if Command::new("ffmpeg.exe")
        .arg("-version")
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Ok("ffmpeg.exe".to_string());
    }
    Err("ffmpeg.exe not found. Set FFMPEG_PATH, place ffmpeg.exe next to the binary, or add ffmpeg to PATH.".to_string())
}

pub struct ScreenGeometry {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: i32,
    pub height: i32,
}

pub fn primary_monitor_geometry() -> ScreenGeometry {
    unsafe {
        let w = win32::GetSystemMetrics(win32::SM_CXSCREEN).max(1);
        let h = win32::GetSystemMetrics(win32::SM_CYSCREEN).max(1);
        ScreenGeometry {
            origin_x: 0,
            origin_y: 0,
            width: w,
            height: h,
        }
    }
}

struct Capturer {
    src_origin_x: i32,
    src_origin_y: i32,
    src_w: i32,
    src_h: i32,
    dst_w: i32,
    dst_h: i32,
    target_hwnd: Option<win32::HWND>,
    hdc_target: win32::HDC,
    hdc_src_mem: win32::HDC,
    hbmp_src: win32::HBITMAP,
    old_src: win32::HGDIOBJ,
    hdc_dst_mem: win32::HDC,
    hbmp_dst: win32::HBITMAP,
    old_dst: win32::HGDIOBJ,
    bmi: win32::BITMAPINFO,
    stride: usize,
    buf: Vec<u8>,
}

impl Capturer {
    fn new(
        src_origin_x: i32,
        src_origin_y: i32,
        src_w: i32,
        src_h: i32,
        dst_w: i32,
        dst_h: i32,
        target_hwnd: Option<win32::HWND>,
    ) -> Result<Self, String> {
        unsafe {
            let hdc_target = win32::GetDC(target_hwnd.unwrap_or(std::ptr::null_mut()));
            if hdc_target.is_null() {
                return Err("GetDC failed".to_string());
            }
            let hdc_src_mem = win32::CreateCompatibleDC(hdc_target);
            let hbmp_src = win32::CreateCompatibleBitmap(hdc_target, src_w, src_h);
            let old_src = win32::SelectObject(hdc_src_mem, hbmp_src);

            let hdc_dst_mem = win32::CreateCompatibleDC(hdc_target);
            let hbmp_dst = win32::CreateCompatibleBitmap(hdc_target, dst_w, dst_h);
            let old_dst = win32::SelectObject(hdc_dst_mem, hbmp_dst);
            win32::SetStretchBltMode(hdc_dst_mem, win32::HALFTONE);

            let mut bmi = win32::BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<win32::BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = dst_w;
            bmi.bmiHeader.biHeight = -dst_h; // top-down BGR24
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 24;
            bmi.bmiHeader.biCompression = win32::BI_RGB;

            let stride = (dst_w as usize * 3).div_ceil(4) * 4;
            let buf = vec![0u8; stride * dst_h as usize];

            Ok(Self {
                src_origin_x,
                src_origin_y,
                src_w,
                src_h,
                dst_w,
                dst_h,
                target_hwnd,
                hdc_target,
                hdc_src_mem,
                hbmp_src,
                old_src,
                hdc_dst_mem,
                hbmp_dst,
                old_dst,
                bmi,
                stride,
                buf,
            })
        }
    }

    fn grab_bgr24(&mut self,cursor_override:Option<(i32,i32)>)->Result<(&[u8],Option<(i32,i32)>),String>{
        let (b,c,_)=self.grab_bgr24_with_roi(cursor_override,None)?;Ok((b,c))
    }
    // One GDI source snapshot gives both the ordinary scaled picture and native crop.
    // If any ROI-specific operation fails, normal capture may still proceed, but no crop is returned.
    fn native_snapshot(&mut self,r:Region)->Result<Option<Vec<u8>>,String>{
        if r.x<0||r.y<0||r.width<=0||r.height<=0||r.width>128||r.height>128||
            r.x.checked_add(r.width).is_none_or(|x|x>self.src_w)||r.y.checked_add(r.height).is_none_or(|y|y>self.src_h){return Err("native ROI bounds".into())}
        unsafe{
            let ok=if let Some(h)=self.target_hwnd{
                win32::PrintWindow(h,self.hdc_src_mem,win32::PW_RENDERFULLCONTENT)!=0||win32::PrintWindow(h,self.hdc_src_mem,0)!=0
            }else{
                win32::BitBlt(self.hdc_src_mem,0,0,self.src_w,self.src_h,self.hdc_target,self.src_origin_x,self.src_origin_y,win32::SRCCOPY)!=0
            };
            if !ok{return Err("native source capture".into())}
            let ok=if self.src_w!=self.dst_w||self.src_h!=self.dst_h{
                win32::StretchBlt(self.hdc_dst_mem,0,0,self.dst_w,self.dst_h,self.hdc_src_mem,0,0,self.src_w,self.src_h,win32::SRCCOPY)
            }else{win32::BitBlt(self.hdc_dst_mem,0,0,self.dst_w,self.dst_h,self.hdc_src_mem,0,0,win32::SRCCOPY)};
            if ok==0{return Err("native source scale".into())}
            // Copy only the bounded native region from that very same source memory bitmap.
            let dc=win32::CreateCompatibleDC(self.hdc_target);if dc.is_null(){return Ok(None)}
            let bmp=win32::CreateCompatibleBitmap(self.hdc_target,r.width,r.height);
            if bmp.is_null(){win32::DeleteDC(dc);return Ok(None)}
            let old=win32::SelectObject(dc,bmp);
            if old.is_null()||old as isize==-1{win32::DeleteObject(bmp);win32::DeleteDC(dc);return Ok(None)}
            let blt=win32::BitBlt(dc,0,0,r.width,r.height,self.hdc_src_mem,r.x,r.y,win32::SRCCOPY);
            let deselect=win32::SelectObject(dc,old);
            let stride=(r.width as usize*3).div_ceil(4)*4;let mut bytes=vec![0u8;stride*r.height as usize];
            let mut bmi=win32::BITMAPINFO::default();bmi.bmiHeader.biSize=std::mem::size_of::<win32::BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth=r.width;bmi.bmiHeader.biHeight=-r.height;bmi.bmiHeader.biPlanes=1;bmi.bmiHeader.biBitCount=24;bmi.bmiHeader.biCompression=win32::BI_RGB;
            let rows=if blt!=0&&!deselect.is_null()&&deselect as isize!=-1{win32::GetDIBits(dc,bmp,0,r.height as u32,bytes.as_mut_ptr().cast(),&mut bmi,win32::DIB_RGB_COLORS)}else{0};
            // Delete the DC before the bitmap if selection restoration unexpectedly failed.
            let dc_ok=win32::DeleteDC(dc)!=0;let bmp_ok=win32::DeleteObject(bmp)!=0;
            Ok((rows==r.height&&dc_ok&&bmp_ok).then_some(bytes))
        }
    }
    fn grab_bgr24_with_roi(
        &mut self,
        cursor_override: Option<(i32, i32)>,region:Option<Region>,
    ) -> Result<(&[u8], Option<(i32, i32)>,Option<Vec<u8>>), String> {
        let native=region.and_then(|r|self.native_snapshot(r).ok());
        unsafe {
            let need_scale = self.src_w != self.dst_w || self.src_h != self.dst_h;
            let (read_dc, read_bmp, old_bmp) = if native.is_some(){
                (self.hdc_dst_mem,self.hbmp_dst,self.old_dst)
            } else if let Some(hwnd) = self.target_hwnd {
                let target_dc = if need_scale {
                    self.hdc_src_mem
                } else {
                    self.hdc_dst_mem
                };
                let ok = win32::PrintWindow(hwnd, target_dc, win32::PW_RENDERFULLCONTENT);
                if ok == 0 && win32::PrintWindow(hwnd, target_dc, 0)==0{
                    return Err("PrintWindow failed".into());
                }
                if need_scale {
                    if win32::StretchBlt(
                        self.hdc_dst_mem,
                        0,
                        0,
                        self.dst_w,
                        self.dst_h,
                        self.hdc_src_mem,
                        0,
                        0,
                        self.src_w,
                        self.src_h,
                        win32::SRCCOPY,
                    )==0{return Err("window scale failed".into());}
                }
                (self.hdc_dst_mem, self.hbmp_dst, self.old_dst)
            } else if need_scale {
                if win32::StretchBlt(
                    self.hdc_dst_mem,
                    0,
                    0,
                    self.dst_w,
                    self.dst_h,
                    self.hdc_target,
                    self.src_origin_x,
                    self.src_origin_y,
                    self.src_w,
                    self.src_h,
                    win32::SRCCOPY,
                )==0{return Err("desktop capture failed".into());}
                (self.hdc_dst_mem, self.hbmp_dst, self.old_dst)
            } else {
                if win32::BitBlt(
                    self.hdc_dst_mem,
                    0,
                    0,
                    self.dst_w,
                    self.dst_h,
                    self.hdc_target,
                    self.src_origin_x,
                    self.src_origin_y,
                    win32::SRCCOPY,
                )==0{return Err("desktop capture failed".into());}
                (self.hdc_dst_mem, self.hbmp_dst, self.old_dst)
            };

            // MSDN: bitmap must NOT be selected into a DC during GetDIBits!
            win32::SelectObject(read_dc, old_bmp);
            let rows = win32::GetDIBits(
                read_dc,
                read_bmp,
                0,
                self.dst_h as u32,
                self.buf.as_mut_ptr().cast(),
                &mut self.bmi,
                win32::DIB_RGB_COLORS,
            );
            win32::SelectObject(read_dc, read_bmp);
            if rows != self.dst_h {
                return Err("Win32 GetDIBits incomplete".to_string());
            }

            // Draw crisp yellow cursor crosshair so model sees exact pointer feedback
            let (cx, cy) = if let Some((ox, oy)) = cursor_override {
                (ox, oy)
            } else {
                let mut pt = win32::POINT::default();
                if win32::GetCursorPos(&mut pt) != 0 {
                    let fx = (((pt.x - self.src_origin_x) as f64 / self.src_w.max(1) as f64)
                        * self.dst_w as f64)
                        .round() as i32;
                    let fy = (((pt.y - self.src_origin_y) as f64 / self.src_h.max(1) as f64)
                        * self.dst_h as f64)
                        .round() as i32;
                    (fx, fy)
                } else {
                    (-1, -1)
                }
            };
            if cx >= 0 && cx < self.dst_w && cy >= 0 && cy < self.dst_h {
                // Non-occluding top-left-tip pointer arrow in `(cx+1..cx+10, cy+1..cy+10)`:
                // Leaves the exact target pixel `(cx, cy)` and its surrounding `[-3..0]` neighborhood
                // 100% untouched so small UI glyphs (`—`, `□`, `×`, checkboxes) are never covered!
                for dy in 1..=10 {
                    let yy = cy + dy;
                    if yy < 0 || yy >= self.dst_h {
                        continue;
                    }
                    let row_span = (11 - dy).min(dy + 2);
                    for dx in 1..=row_span {
                        let xx = cx + dx;
                        if xx < 0 || xx >= self.dst_w {
                            continue;
                        }
                        let is_border = dx == 1 || dy == 1 || dx == row_span || dy == 10;
                        let off = yy as usize * self.stride + xx as usize * 3;
                        if is_border {
                            self.buf[off] = 20;
                            self.buf[off + 1] = 20;
                            self.buf[off + 2] = 20;
                        } else {
                            self.buf[off] = 40;
                            self.buf[off + 1] = 235;
                            self.buf[off + 2] = 255;
                        }
                    }
                }
            }
            let cap_cursor = if cx >= 0 && cx < self.dst_w && cy >= 0 && cy < self.dst_h {
                Some((cx, cy))
            } else {
                None
            };
            Ok((&self.buf, cap_cursor,native.flatten()))
        }
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        unsafe {
            win32::SelectObject(self.hdc_src_mem, self.old_src);
            win32::DeleteObject(self.hbmp_src);
            win32::DeleteDC(self.hdc_src_mem);

            win32::SelectObject(self.hdc_dst_mem, self.old_dst);
            win32::DeleteObject(self.hbmp_dst);
            win32::DeleteDC(self.hdc_dst_mem);

            win32::ReleaseDC(
                self.target_hwnd.unwrap_or(std::ptr::null_mut()),
                self.hdc_target,
            );
        }
    }
}

pub fn split_sps_pps_and_slice(au: &[u8]) -> (Vec<u8>, Vec<u8>, bool) {
    let mut pos_list = Vec::new();
    let mut i = 0;
    let n = au.len();
    while i + 3 < n {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 0 && au[i + 3] == 1 {
            pos_list.push((i, 4usize));
            i += 4;
        } else if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            pos_list.push((i, 3usize));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut hdr = Vec::new();
    let mut body = Vec::new();
    let mut is_idr = false;
    for (k, &(pos, scl)) in pos_list.iter().enumerate() {
        let end = pos_list.get(k + 1).map(|p| p.0).unwrap_or(n);
        if pos + scl >= end {
            continue;
        }
        let ntype = au[pos + scl] & 0x1F;
        match ntype {
            7 | 8 => hdr.extend_from_slice(&au[pos..end]),
            5 => {
                is_idr = true;
                body.extend_from_slice(&au[pos..end]);
            }
            1 => body.extend_from_slice(&au[pos..end]),
            _ => {}
        }
    }
    if !is_idr {
        hdr.clear();
    }
    (hdr, body, is_idr)
}

pub const CURSOR_MASK_HALF_BOX_PX: i32 = 28;
pub const TILE_COLS: usize = 8;
pub const TILE_ROWS: usize = 4;
pub const TILE_COUNT: usize = TILE_COLS * TILE_ROWS;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FenceSyncReport {
    pub fence_rel_ms: i64,
    pub fence_seq: u64,
    pub screen_mad: f64,
    pub tile_max_mad: f64,
    pub timed_out: bool,
    pub capture_seq:u64,
    pub capture_ntp_ms:i64,
    pub push_ntp_ms:i64,
    pub frame_size:[usize;2],
}

/// Computes cursor-masked `(screen_mad, tile_max_mad)` over two uncompressed `BGR24` frames:
/// - Ignores `±28 px` around every valid `(cx, cy)` (`cx >= 0 && cy >= 0`) in `ignore_cursors`
///   (covering both pre-action `baseline_cursor` and post-action `post_cursor_xy`).
/// - Partitions the frame into `8 cols × 4 rows = 32` local tiles and computes both global `screen_mad`
///   and maximum per-tile `tile_max_mad` (`0.0..255.0`, rounded to 2 decimal places; `-1.0` if missing/invalid).
pub fn compute_bgr24_screen_and_tile_mad(
    base: &[u8],
    curr: &[u8],
    w: usize,
    h: usize,
    ignore_cursors: &[Option<(i32, i32)>],
) -> (f64, f64) {
    if w == 0 || h == 0 {
        return (-1.0, -1.0);
    }
    let tight_stride = w * 3;
    let padded_stride = tight_stride.div_ceil(4) * 4;
    let stride = if base.len() == tight_stride * h && curr.len() == tight_stride * h {
        tight_stride
    } else if base.len() >= padded_stride * h && curr.len() >= padded_stride * h {
        padded_stride
    } else if base.len() >= tight_stride * h && curr.len() >= tight_stride * h {
        tight_stride
    } else {
        return (-1.0, -1.0);
    };

    let mut valid_cursors = [(0i32, 0i32); 8];
    let mut n_cur = 0usize;
    for c in ignore_cursors.iter().flatten() {
        if c.0 >= 0 && c.1 >= 0 && n_cur < valid_cursors.len() && !valid_cursors[..n_cur].contains(c)
        {
            valid_cursors[n_cur] = *c;
            n_cur += 1;
        }
    }
    let cursors = &valid_cursors[..n_cur];

    let mut total_diff: u64 = 0;
    let mut total_ch: u64 = 0;
    let mut tile_diff = [0u64; TILE_COUNT];
    let mut tile_ch = [0u64; TILE_COUNT];

    for y in 0..h {
        let row_idx = (y * TILE_ROWS) / h;
        let row_base = y * stride;
        let a_row = &base[row_base..row_base + tight_stride];
        let b_row = &curr[row_base..row_base + tight_stride];
        let yi = y as i32;

        let mut row_cursors = [0i32; 8];
        let mut n_rc = 0usize;
        for &(cx, cy) in cursors {
            if (yi - cy).abs() <= CURSOR_MASK_HALF_BOX_PX {
                row_cursors[n_rc] = cx;
                n_rc += 1;
            }
        }

        if n_rc == 0 {
            for col in 0..TILE_COLS {
                let x0 = (col * w).div_ceil(TILE_COLS);
                let x1 = ((col + 1) * w).div_ceil(TILE_COLS).min(w);
                if x0 >= x1 {
                    continue;
                }
                let mut t_d: u64 = 0;
                for x in x0..x1 {
                    let off = x * 3;
                    t_d += (a_row[off] as i32 - b_row[off] as i32).unsigned_abs() as u64
                        + (a_row[off + 1] as i32 - b_row[off + 1] as i32).unsigned_abs() as u64
                        + (a_row[off + 2] as i32 - b_row[off + 2] as i32).unsigned_abs() as u64;
                }
                let ch = ((x1 - x0) * 3) as u64;
                let tidx = row_idx * TILE_COLS + col;
                tile_diff[tidx] += t_d;
                tile_ch[tidx] += ch;
                total_diff += t_d;
                total_ch += ch;
            }
        } else {
            let rcs = &row_cursors[..n_rc];
            for x in 0..w {
                let xi = x as i32;
                if rcs.iter().any(|&cx| (xi - cx).abs() <= CURSOR_MASK_HALF_BOX_PX) {
                    continue;
                }
                let col = (x * TILE_COLS) / w;
                let tidx = row_idx * TILE_COLS + col;
                let off = x * 3;
                let d = (a_row[off] as i32 - b_row[off] as i32).unsigned_abs() as u64
                    + (a_row[off + 1] as i32 - b_row[off + 1] as i32).unsigned_abs() as u64
                    + (a_row[off + 2] as i32 - b_row[off + 2] as i32).unsigned_abs() as u64;
                tile_diff[tidx] += d;
                tile_ch[tidx] += 3;
                total_diff += d;
                total_ch += 3;
            }
        }
    }

    let round2 = |v: f64| (v * 100.0).round() / 100.0;
    let screen_mad = if total_ch == 0 {
        0.0
    } else {
        round2(total_diff as f64 / total_ch as f64)
    };
    let mut max_tile = 0.0_f64;
    for i in 0..TILE_COUNT {
        if tile_ch[i] > 0 {
            let m = tile_diff[i] as f64 / tile_ch[i] as f64;
            if m > max_tile {
                max_tile = m;
            }
        }
    }
    let tile_max_mad = round2(max_tile);
    (screen_mad, tile_max_mad)
}

#[derive(Clone)]
struct BaselineSnapshot {
    bgr: Arc<Vec<u8>>,
    width: usize,
    height: usize,
    frame_cursor: Option<(i32, i32)>,
    caller_cursor: Option<(i32, i32)>,
}

#[derive(Clone,Copy)]
struct NativeInspectTiming{period:Duration,ordinary_receipt:Duration,key_receipt:Duration,metadata_admission:Duration}
#[derive(Clone,Copy)]
pub(crate) struct InspectWindow{pub floor:Instant,pub seq0:u64,pub deadline:Instant,pub budget:Duration,pub metadata_admission:Duration}
struct FrameFenceInner {
    wake_now: bool,
    flush_double: bool,
    stopped: bool,
    latest_seq: u64,
    latest_cap_ntp_ms: i64,
    latest_cap_instant: Option<Instant>,
    latest_cap_bgr: Option<Arc<Vec<u8>>>,
    latest_cap_width: usize,
    latest_cap_height: usize,
    latest_cap_cursor: Option<(i32, i32)>,
    first_push_instant: Option<Instant>,
    last_push_rel_ms: i64,
    last_push_seq: u64,
    last_push_cap_instant: Option<Instant>,
    last_push_completed_at:Option<Instant>,
    native_timing:Option<NativeInspectTiming>,
    native_flight:Option<(u64,Instant)>,
    last_push_capture_seq:u64,
    last_push_cap_ntp_ms:i64,
    last_push_ntp_ms:i64,
    last_push_bgr: Option<Arc<Vec<u8>>>,
    last_push_width: usize,
    last_push_height: usize,
    last_push_cursor: Option<(i32, i32)>,
    baseline: Option<BaselineSnapshot>,
}

impl Default for FrameFenceInner {
    fn default() -> Self {
        Self {
            wake_now: false,
            flush_double: false,
            stopped: false,
            latest_seq: 0,
            latest_cap_ntp_ms: 0,
            latest_cap_instant: None,
            latest_cap_bgr: None,
            latest_cap_width: 0,
            latest_cap_height: 0,
            latest_cap_cursor: None,
            first_push_instant: None,
            last_push_rel_ms: -1,
            last_push_seq: 0,
            last_push_cap_instant: None,
            last_push_completed_at:None,native_timing:None,native_flight:None,
            last_push_capture_seq:0,
            last_push_cap_ntp_ms:0,
            last_push_ntp_ms:0,
            last_push_bgr: None,
            last_push_width: 0,
            last_push_height: 0,
            last_push_cursor: None,
            baseline: None,
        }
    }
}

/// OpenDive v10 Monotonic Crystal-Oscillator `DisplayFrameFence` causal barrier:
/// - Anchors `first_push_instant` at `pushed_seq == 1` (`rtc.push_video` frame 1) for 100% clock-skew immunity.
/// - Tracks uncompressed `BGR24` frames + cursor coordinates to report `screen_mad` & `8×4` `tile_max_mad`.
#[derive(Default)]
pub struct FrameFence {
    inner: Mutex<FrameFenceInner>,
    cap_cvar: Condvar,
    push_cvar: Condvar,
}

impl FrameFence {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn latest_push_rel_ms(&self) -> i64 {
        self.inner
            .lock()
            .map(|g| g.last_push_rel_ms)
            .unwrap_or(-1)
    }

    pub fn latest_push_seq(&self) -> u64 {
        self.inner.lock().map(|g| g.last_push_seq).unwrap_or(0)
    }

    pub fn notify_stop(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.stopped = true;
            g.wake_now = true;
        }
        self.cap_cvar.notify_all();
        self.push_cvar.notify_all();
    }

    pub fn wait_next_tick(&self, wait_dur: Duration) {
        if wait_dur.is_zero() {
            return;
        }
        if let Ok(mut g) = self.inner.lock() {
            if g.wake_now || g.stopped {
                g.wake_now = false;
                return;
            }
            if let Ok((mut g2, _)) = self.cap_cvar.wait_timeout(g, wait_dur) {
                g2.wake_now = false;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn notify_pushed_frame(
        &self,
        seq: u64,
        cap_ntp_ms: i64,
        cap_instant: Instant,
        push_instant: Instant,
        bgr: Option<Arc<Vec<u8>>>,
        width: usize,
        height: usize,
        cursor_xy: Option<(i32, i32)>,
    ) -> u64 {
        let mut actual_seq=0;
        if let Ok(mut g) = self.inner.lock() {
            g.latest_seq = seq;
            g.latest_cap_ntp_ms = cap_ntp_ms;
            let pushed_seq = g.last_push_seq + 1;
            actual_seq=pushed_seq;
            let origin = if pushed_seq == 1 {
                *g.first_push_instant.insert(push_instant)
            } else {
                *g.first_push_instant.get_or_insert(push_instant)
            };
            g.last_push_seq = pushed_seq;
            g.last_push_rel_ms = push_instant.saturating_duration_since(origin).as_millis() as i64;
            g.last_push_cap_instant = Some(cap_instant);g.last_push_completed_at=Some(push_instant);
            g.last_push_capture_seq=seq;g.last_push_cap_ntp_ms=cap_ntp_ms;g.last_push_ntp_ms=now_ntp_ms();
            g.last_push_bgr=bgr;g.last_push_width=width;g.last_push_height=height;g.last_push_cursor=cursor_xy;
        }
        self.push_cvar.notify_all();
        actual_seq
    }

    #[allow(dead_code)]
    pub fn notify_pushed(&self, seq: u64, cap_ntp_ms: i64) {
        let now = Instant::now();
        self.notify_pushed_frame(seq, cap_ntp_ms, now, now, None, 0, 0, None);
    }

    /// Records the live `BGR24` frame immediately upon `Capturer::grab_bgr24` completion (zero pipe delay!),
    /// and returns `true` if `wait_after_settle_report` requested a back-to-back flush write so `ffmpeg 7`'s
    /// 1-packet demuxer handoff flushes the post-settle frame onto WebRTC RTP in `< 15 ms` (`timed_out = false`).
    #[allow(clippy::too_many_arguments)]
    pub fn notify_captured_frame(
        &self,
        seq: u64,
        cap_ntp_ms: i64,
        cap_instant: Instant,
        bgr: Arc<Vec<u8>>,
        width: usize,
        height: usize,
        cursor_xy: Option<(i32, i32)>,
    ) -> bool {
        if let Ok(mut g) = self.inner.lock() {
            g.latest_seq = seq;
            g.latest_cap_ntp_ms = cap_ntp_ms;
            g.latest_cap_instant = Some(cap_instant);
            g.latest_cap_bgr = Some(bgr);
            g.latest_cap_width = width;
            g.latest_cap_height = height;
            g.latest_cap_cursor = cursor_xy;
            if g.flush_double && cap_instant.elapsed() < Duration::from_millis(50) {
                g.flush_double = false;
                return true;
            }
        }
        false
    }

    /// Snapshots the latest live pre-action raw `BGR24` frame and cursor position as `baseline`.
    pub fn snapshot_action_baseline(&self, cursor_xy: Option<(i32, i32)>) {
        if let Ok(mut g) = self.inner.lock() {
            if let Some(ref bgr) = g.latest_cap_bgr {
                g.baseline = Some(BaselineSnapshot {
                    bgr: Arc::clone(bgr),
                    width: g.latest_cap_width,
                    height: g.latest_cap_height,
                    frame_cursor: g.latest_cap_cursor,
                    caller_cursor: cursor_xy,
                });
            } else if let Some(ref bgr) = g.last_push_bgr {
                g.baseline = Some(BaselineSnapshot {
                    bgr: Arc::clone(bgr),
                    width: g.last_push_width,
                    height: g.last_push_height,
                    frame_cursor: g.last_push_cursor,
                    caller_cursor: cursor_xy,
                });
            } else {
                g.baseline = None;
            }
        }
    }

    // Separate post-action observation window. The legacy synchronous path is
    // untouched; native paced AU completion is not an 88+220ms guarantee.
    pub fn configure_native_timing(&self,period:Duration,ordinary_receipt:Duration,key_receipt:Duration,metadata_admission:Duration){
        if period.is_zero()||ordinary_receipt.is_zero()||key_receipt<ordinary_receipt||metadata_admission.is_zero(){return}
        if let Ok(mut g)=self.inner.lock(){g.native_timing=Some(NativeInspectTiming{period,ordinary_receipt,key_receipt,metadata_admission});}
    }
    pub fn note_native_flight(&self,seq:u64,deadline:Instant){
        if let Ok(mut g)=self.inner.lock(){g.native_flight=Some((seq,deadline));}self.push_cvar.notify_all();
    }
    pub fn clear_native_flight(&self,seq:u64){
        if let Ok(mut g)=self.inner.lock(){if g.native_flight.is_some_and(|p|p.0==seq){g.native_flight=None;}}self.push_cvar.notify_all();
    }
    pub fn begin_inspect_window(&self,settle_ms:u64,legacy_ms:u64,cancel:impl Fn()->bool)->Option<InspectWindow>{
        let settle=Instant::now()+Duration::from_millis(settle_ms);
        loop{
            if cancel()||self.inner.lock().ok()?.stopped{return None}
            let left=settle.saturating_duration_since(Instant::now());
            if left.is_zero(){break}
            thread::sleep(left.min(Duration::from_millis(20)));
        }
        let floor=Instant::now();let mut g=self.inner.lock().ok()?;
        if g.stopped||cancel(){return None}
        // The previous AU may have been captured before the action. Give it
        // only its real remaining resource budget, then enough for a fresh
        // capture plus the actual bounded ordinary/key AU and DC announce.
        // Not a frame-age permission, and not a remote decode claim.
        let (budget,meta)=if let Some(t)=g.native_timing{
            let pending=g.native_flight.map(|p|p.1.saturating_duration_since(floor).min(t.key_receipt)).unwrap_or_default();
            let observed=g.last_push_cap_instant.zip(g.last_push_completed_at).map(|(c,p)|p.saturating_duration_since(c)).unwrap_or_default();
            let next=t.key_receipt.max(t.ordinary_receipt).max(observed.min(t.key_receipt));
            (pending.saturating_add(next).saturating_add(t.period.saturating_mul(2)).saturating_add(t.metadata_admission),t.metadata_admission)
        }else{(Duration::from_millis(legacy_ms),Duration::from_millis(300))};
        let seq0=g.last_push_seq;g.wake_now=true;g.flush_double=true;self.cap_cvar.notify_all();
        Some(InspectWindow{floor,seq0,deadline:floor+budget,budget,metadata_admission:meta})
    }
    pub fn wait_inspect_frame(&self,win:&InspectWindow,after_seq:u64,post_cursor:Option<(i32,i32)>,cancel:impl Fn()->bool)->FenceSyncReport{
        let empty=||FenceSyncReport{fence_rel_ms:-1,fence_seq:0,screen_mad:-1.0,tile_max_mad:-1.0,timed_out:true,capture_seq:0,capture_ntp_ms:0,push_ntp_ms:0,frame_size:[0,0]};
        let (mut report,base,current)={
            let Ok(mut g)=self.inner.lock()else{return empty()};
            let mut valid=false;
            loop{
                if cancel()||g.stopped{break}
                if g.last_push_seq>after_seq.max(win.seq0)&&g.last_push_cap_instant.is_some_and(|t|t>=win.floor)&&g.last_push_capture_seq>0&&g.last_push_cap_ntp_ms>0&&g.last_push_ntp_ms>0&&g.last_push_bgr.is_some(){valid=true;break}
                let left=win.deadline.saturating_duration_since(Instant::now());if left.is_zero(){break}
                match self.push_cvar.wait_timeout(g,left.min(Duration::from_millis(20))){Ok((q,_))=>g=q,Err(_)=>return empty()}
            }
            if !valid{return empty()}
            let curr=g.last_push_bgr.as_ref().map(|raw|(raw.clone(),g.last_push_width,g.last_push_height,g.last_push_cursor));
            (FenceSyncReport{fence_rel_ms:g.last_push_rel_ms,fence_seq:g.last_push_seq,screen_mad:-1.0,tile_max_mad:-1.0,timed_out:false,capture_seq:g.last_push_capture_seq,capture_ntp_ms:g.last_push_cap_ntp_ms,push_ntp_ms:g.last_push_ntp_ms,frame_size:[g.last_push_width,g.last_push_height]},g.baseline.clone(),curr)
        };
        if let (Some(base),Some((raw,w,h,cursor)))=(base,current){
            if base.width==w&&base.height==h&&w>0&&h>0{let (mad,tile)=compute_bgr24_screen_and_tile_mad(&base.bgr,&raw,w,h,&[base.frame_cursor,base.caller_cursor,cursor,post_cursor]);report.screen_mad=mad;report.tile_max_mad=tile;}
        }
        if cancel(){return empty()}
        report
    }

    /// Sleeps `settle_ms` (`88 ms`), wakes capture to grab & push a fresh post-settle frame onto WebRTC
    /// (up to `timeout_ms = 220 ms`), and computes cursor-masked `screen_mad` & `8×4` `tile_max_mad`.
    pub fn wait_after_settle_report(
        &self,
        settle_ms: u64,
        timeout_ms: u64,
        post_cursor_xy: Option<(i32, i32)>,
    ) -> FenceSyncReport {
        if settle_ms > 0 {
            let settle_deadline = Instant::now() + Duration::from_millis(settle_ms);
            loop {
                if let Ok(g) = self.inner.lock() {
                    if g.stopped {
                        break;
                    }
                }
                let now = Instant::now();
                if now >= settle_deadline {
                    break;
                }
                thread::sleep((settle_deadline - now).min(Duration::from_millis(24)));
            }
        }

        let after_settle = Instant::now();
        let deadline = after_settle + Duration::from_millis(timeout_ms);

        let (fence_rel_ms, fence_seq, timed_out, capture_seq,capture_ntp_ms,push_ntp_ms,frame_size,base_snap,curr_snap) = {
            let Ok(mut g) = self.inner.lock() else {
                return FenceSyncReport {
                    fence_rel_ms: -1,
                    fence_seq: 0,
                    screen_mad: -1.0,
                    tile_max_mad: -1.0,
                    timed_out: true,capture_seq:0,capture_ntp_ms:0,push_ntp_ms:0,frame_size:[0,0],
                };
            };
            let seq0 = g.last_push_seq;
            if timeout_ms > 0 && !g.stopped {
                g.wake_now = true;
                g.flush_double = true;
                self.cap_cvar.notify_all();
            }
            let mut is_timeout = false;
            if timeout_ms > 0 {
                loop {
                    let fresh_ready = g.last_push_seq > seq0
                        && g.last_push_cap_instant
                            .map(|t| t >= after_settle)
                            .unwrap_or(false);
                    if g.stopped {is_timeout=true;break;}
                    if fresh_ready {break;}
                    let now = Instant::now();
                    if now >= deadline {
                        is_timeout = true;
                        break;
                    }
                    let slice = (deadline - now).min(Duration::from_millis(20));
                    match self.push_cvar.wait_timeout(g, slice) {
                        Ok((g2, _)) => g = g2,
                        Err(_) => {
                            return FenceSyncReport {
                                fence_rel_ms: -1,
                                fence_seq: 0,
                                screen_mad: -1.0,
                                tile_max_mad: -1.0,
                                timed_out: true,capture_seq:0,capture_ntp_ms:0,push_ntp_ms:0,frame_size:[0,0],
                            };
                        }
                    }
                }
            }
            let b_snap = g.baseline.clone();
            // Compare exactly the successfully pushed post-settle frame, never a newer unpushed capture.
            let c_snap=g.last_push_bgr.as_ref().map(|arc|(Arc::clone(arc),g.last_push_width,g.last_push_height,g.last_push_cursor));
            let valid=g.last_push_seq>0&&g.last_push_capture_seq>0&&g.last_push_cap_ntp_ms>0&&g.last_push_ntp_ms>0&&c_snap.is_some();
            if timeout_ms>0&&(!valid||g.stopped){is_timeout=true}
            (g.last_push_rel_ms,g.last_push_seq,is_timeout,g.last_push_capture_seq,g.last_push_cap_ntp_ms,g.last_push_ntp_ms,[g.last_push_width,g.last_push_height],b_snap,c_snap)
        };

        let (screen_mad, tile_max_mad) = match (base_snap, curr_snap) {
            (Some(base), Some((curr_bgr, cw, ch, curr_frame_cursor)))
                if base.width == cw && base.height == ch && cw > 0 && ch > 0 =>
            {
                compute_bgr24_screen_and_tile_mad(
                    &base.bgr,
                    &curr_bgr,
                    cw,
                    ch,
                    &[
                        base.frame_cursor,
                        base.caller_cursor,
                        curr_frame_cursor,
                        post_cursor_xy,
                    ],
                )
            }
            _ => (-1.0, -1.0),
        };

        FenceSyncReport {
            fence_rel_ms,
            fence_seq,
            screen_mad,
            tile_max_mad,
            timed_out,capture_seq,capture_ntp_ms,push_ntp_ms,frame_size,
        }
    }

    #[allow(dead_code)]
    pub fn wait_for_fresh_frame(
        &self,
        min_ntp_ms: i64,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Option<i64> {
        let deadline = Instant::now() + timeout;
        let seq0 = {
            let Ok(mut g) = self.inner.lock() else {
                return None;
            };
            let s0 = g.latest_seq;
            g.wake_now = true;
            self.cap_cvar.notify_all();
            s0
        };
        let Ok(mut g) = self.inner.lock() else {
            return None;
        };
        loop {
            if g.latest_seq > seq0 && g.latest_cap_ntp_ms >= min_ntp_ms {
                return Some(g.latest_cap_ntp_ms);
            }
            if cancel.load(Ordering::Relaxed) || g.stopped {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return if g.latest_seq > seq0 {
                    Some(g.latest_cap_ntp_ms)
                } else {
                    None
                };
            }
            let slice = (deadline - now).min(Duration::from_millis(25));
            match self.push_cvar.wait_timeout(g, slice) {
                Ok((g2, _)) => g = g2,
                Err(_) => return None,
            }
        }
    }
}

struct PendingFrameMeta {
    seq: u64,
    cap_ntp_ms: i64,
    cap_instant: Instant,
    bgr: Arc<Vec<u8>>,
    width: usize,
    height: usize,
    cursor_xy: Option<(i32, i32)>,
}

fn peek_pipe_avail(handle: win32::HANDLE) -> u32 {
    let mut avail: win32::DWORD = 0;
    let ok = unsafe {
        win32::PeekNamedPipe(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut avail,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        avail
    } else {
        0
    }
}

pub struct CapturePipeline {
    stop_flag: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    t_cap: Option<JoinHandle<()>>,
    t_read: Option<JoinHandle<()>>,
    pub frames_pushed: Arc<AtomicU64>,
    pub keyframes_pushed: Arc<AtomicU64>,
    pub pli_requests: Arc<AtomicU64>,
    pub fence: Arc<FrameFence>,
    last_frame: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    failure: Arc<Mutex<Option<String>>>,
    width: i32,
    height: i32,
}

impl CapturePipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        rtc: Arc<RtcPeer>,
        width: i32,
        height: i32,
        fps: u32,
        src_origin_x: i32,
        src_origin_y: i32,
        src_w: i32,
        src_h: i32,
        target_hwnd: Option<win32::HWND>,
        cursor_xy: Option<(Arc<AtomicI32>, Arc<AtomicI32>)>,
        force_keyframe: Arc<AtomicBool>,
        recorder: Option<Arc<SessionRecorder>>,
        authority:Option<Arc<FrameAuthority>>,
        roi:Option<Arc<RoiAuthority>>,
    ) -> Result<Self, String> {
        // The tested Rust/relay backend uses in-process Media Foundation. All original legacy FFmpeg stays unchanged.
        if rtc.is_rust(){return Self::start_mf(rtc,width,height,fps,src_origin_x,src_origin_y,src_w,src_h,target_hwnd,cursor_xy,force_keyframe,recorder,authority,roi);}
        let ffmpeg = find_ffmpeg()?;
        logx::info(
            "VIDEO",
            &format!(
                "Starting {}x{}@{}fps H.264 stream (src {}x{}, mode={}, ffmpeg={})",
                width,
                height,
                fps,
                src_w,
                src_h,
                if target_hwnd.is_some() {
                    "PrintWindow"
                } else {
                    "Desktop"
                },
                ffmpeg
            ),
        );
        rtc.configure_video(width, height);

        let fps_str = fps.max(1).to_string();
        let gop_str = (fps.max(2) / 2).max(2).to_string(); // ~0.5s GOP (e.g. 4 frames @ 8fps)
        let size_str = format!("{}x{}", width, height);
        let mut child = Command::new(&ffmpeg)
            .args([
                "-loglevel",
                "error",
                "-fflags",
                "nobuffer",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgr24",
                "-s",
                &size_str,
                "-r",
                &fps_str,
                "-i",
                "pipe:0",
                "-threads",
                "1",
                "-filter_threads",
                "1",
                "-c:v",
                "libx264",
                "-profile:v",
                "baseline",
                "-level",
                "3.1",
                "-pix_fmt",
                "yuv420p",
                "-g",
                &gop_str,
                "-keyint_min",
                "1",
                "-bf",
                "0",
                "-tune",
                "zerolatency",
                "-preset",
                "ultrafast",
                "-x264-params",
                "threads=1:aud=1:slices=1:repeat-headers=1:annexb=1:rc-lookahead=0:sync-lookahead=0:bframes=0:sliced-threads=0",
                "-flush_packets",
                "1",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Failed spawning ffmpeg: {}", e))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed opening ffmpeg stdin".to_string())?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed opening ffmpeg stdout".to_string())?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let frames_pushed = Arc::new(AtomicU64::new(0));
        let keyframes_pushed = Arc::new(AtomicU64::new(0));
        let pli_requests = Arc::new(AtomicU64::new(0));
        let fence = FrameFence::new();
        let pending_meta: Arc<Mutex<VecDeque<PendingFrameMeta>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(16)));
        let last_frame: Arc<Mutex<Option<Arc<Vec<u8>>>>> = Arc::new(Mutex::new(None));

        let hwnd_addr = target_hwnd.map(|h| h as usize);
        let stop_cap = stop_flag.clone();
        let last_cap = last_frame.clone();
        let fence_cap = fence.clone();
        let meta_cap = pending_meta.clone();
        let t_cap = thread::spawn(move || {
            let hwnd_opt = hwnd_addr.map(|a| a as win32::HWND);
            let mut capturer = match Capturer::new(
                src_origin_x,
                src_origin_y,
                src_w,
                src_h,
                width,
                height,
                hwnd_opt,
            ) {
                Ok(c) => c,
                Err(e) => {
                    logx::error("VIDEO", &format!("Capturer init error: {}", e));
                    return;
                }
            };
            let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
            let mut first = true;
            let mut seq: u64 = 0;
            while !stop_cap.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                let cap_ntp = now_ntp_ms();
                let cxy = cursor_xy
                    .as_ref()
                    .map(|(ax, ay)| (ax.load(Ordering::Relaxed), ay.load(Ordering::Relaxed)));
                match capturer.grab_bgr24(cxy) {
                    Ok((bgr, cap_cursor)) => {
                        if first {
                            first = false;
                            let sample_sum: u64 = bgr.iter().step_by(997).map(|&b| b as u64).sum();
                            let sample_cnt = (bgr.len() / 997).max(1) as u64;
                            logx::info(
                                "VIDEO",
                                &format!(
                                    "First live frame captured ({} B, mean={:.1})",
                                    bgr.len(),
                                    sample_sum as f64 / sample_cnt as f64
                                ),
                            );
                        }
                        let frame_arc = Arc::new(bgr.to_vec());
                        if let Ok(mut g) = last_cap.lock() {
                            *g = Some(Arc::clone(&frame_arc));
                        }
                        seq += 1;
                        let need_flush_dup = fence_cap.notify_captured_frame(
                            seq,
                            cap_ntp,
                            t0,
                            Arc::clone(&frame_arc),
                            width as usize,
                            height as usize,
                            cap_cursor,
                        );
                        let push_count = if need_flush_dup { 2usize } else { 1usize };
                        let mut write_failed = false;
                        for rep in 0..push_count {
                            if rep > 0 {
                                seq += 1;
                            }
                            if let Ok(mut mq) = meta_cap.lock() {
                                if mq.len() >= 32 {
                                    mq.pop_front();
                                }
                                mq.push_back(PendingFrameMeta {
                                    seq,
                                    cap_ntp_ms: cap_ntp,
                                    cap_instant: t0,
                                    bgr: Arc::clone(&frame_arc),
                                    width: width as usize,
                                    height: height as usize,
                                    cursor_xy: cap_cursor,
                                });
                            }
                            if stdin.write_all(bgr).is_err() {
                                write_failed = true;
                                break;
                            }
                            let _ = stdin.flush();
                        }
                        if write_failed {
                            break;
                        }
                    }
                    Err(e) => {
                        logx::warn("VIDEO", &format!("Capture frame failed: {}", e));
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                let elapsed = t0.elapsed();
                if elapsed < period {
                    fence_cap.wait_next_tick(period - elapsed);
                }
            }
        });

        let stop_rd = stop_flag.clone();
        let fp = frames_pushed.clone();
        let kp = keyframes_pushed.clone();
        let pr = pli_requests.clone();
        let fence_rd = fence.clone();
        let meta_rd = pending_meta;
        let t_read = thread::spawn(move || {
            const AUD: [u8; 5] = [0, 0, 0, 1, 9];
            let pipe_handle = stdout.as_raw_handle() as win32::HANDLE;
            let mut buf = Vec::with_capacity(131_072);
            let mut chunk = vec![0u8; 65_536];
            let mut last_idr: Option<(Vec<u8>, Vec<u8>)> = None;
            let mut fallback_seq: u64 = 0;

            let mut push_one_au = |au_bytes: &[u8]| {
                let (hdr, body, is_idr) = split_sps_pps_and_slice(au_bytes);
                if body.is_empty() {
                    return;
                }
                if is_idr && !hdr.is_empty() {
                    last_idr = Some((hdr.clone(), body.clone()));
                }
                let meta = meta_rd
                    .lock()
                    .ok()
                    .and_then(|mut mq| mq.pop_front())
                    .unwrap_or_else(|| {
                        fallback_seq += 1;
                        PendingFrameMeta {
                            seq: fallback_seq,
                            cap_ntp_ms: now_ntp_ms(),
                            cap_instant: Instant::now(),
                            bgr: Arc::new(Vec::new()),
                            width: 0,
                            height: 0,
                            cursor_xy: None,
                        }
                    });

                // Clear legacy inspect flag without EVER replaying a stale pre-action IDR!
                let _ = force_keyframe.swap(false, Ordering::SeqCst);
                let need_pli = rtc.take_keyframe_request();
                if need_pli {
                    pr.fetch_add(1, Ordering::Relaxed);
                    // Only on genuine WebRTC packet-loss PLI when current AU is a P-frame,
                    // send cached SPS/PPS+IDR recovery header WITHOUT dropping the live frame!
                    if !is_idr && !rtc.is_rust() {
                        if let Some((ref lhdr, ref lbody)) = last_idr {
                            rtc.push_video(lhdr, lbody, width, height, true);
                            if let Some(ref rec) = recorder {
                                rec.record_video_au(lhdr, lbody, width, height, true, true);
                            }
                            kp.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }

                if rtc.is_rust() {
                    if !rtc.push_video_checked(&hdr, &body, width, height, is_idr, meta.cap_instant) { return; }
                } else { rtc.push_video(&hdr, &body, width, height, is_idr); }
                let push_inst = Instant::now();
                let bgr_opt = if meta.width > 0 && meta.height > 0 && !meta.bgr.is_empty() {
                    Some(meta.bgr)
                } else {
                    None
                };
                fence_rd.notify_pushed_frame(
                    meta.seq,
                    meta.cap_ntp_ms,
                    meta.cap_instant,
                    push_inst,
                    bgr_opt,
                    meta.width,
                    meta.height,
                    meta.cursor_xy,
                );
                if let Some(ref rec) = recorder {
                    rec.record_video_au(&hdr, &body, width, height, is_idr, false);
                }
                fp.fetch_add(1, Ordering::Relaxed);
                if is_idr {
                    kp.fetch_add(1, Ordering::Relaxed);
                }
            };

            while !stop_rd.load(Ordering::Relaxed) {
                let n = match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&chunk[..n]);

                // 1. Flush any complete back-to-back Access Units delimited by next AUD
                while let Some(p1) = find_bytes(&buf, &AUD) {
                    let search_from = p1 + AUD.len();
                    if let Some(rel_p2) = find_bytes(&buf[search_from..], &AUD) {
                        let p2 = search_from + rel_p2;
                        let au_start = (p1 + AUD.len() + 1).min(p2);
                        push_one_au(&buf[au_start..p2]);
                        buf.drain(..p2);
                    } else {
                        break;
                    }
                }

                // 2. Zero-stall immediate single-frame flush (`slices=1`, `rc-lookahead=0`):
                // Avoid waiting +125ms for frame N+1's AUD if ffmpeg already finished writing frame N!
                if let Some(p1) = find_bytes(&buf, &AUD) {
                    let au_start = (p1 + AUD.len() + 1).min(buf.len());
                    if au_start < buf.len() && peek_pipe_avail(pipe_handle) == 0 {
                        let (_, probe_body, _) = split_sps_pps_and_slice(&buf[au_start..]);
                        if !probe_body.is_empty() {
                            thread::sleep(Duration::from_millis(2));
                            if peek_pipe_avail(pipe_handle) == 0 {
                                push_one_au(&buf[au_start..]);
                                buf.clear();
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            stop_flag,
            child: Arc::new(Mutex::new(Some(child))),
            t_cap: Some(t_cap),
            t_read: Some(t_read),
            frames_pushed,
            keyframes_pushed,
            pli_requests,
            fence,
            last_frame,
            failure: Arc::new(Mutex::new(None)),
            width,
            height,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn start_mf(
        rtc: Arc<RtcPeer>, width:i32,height:i32,fps:u32,
        src_origin_x:i32,src_origin_y:i32,src_w:i32,src_h:i32,
        target_hwnd:Option<win32::HWND>,
        cursor_xy:Option<(Arc<AtomicI32>,Arc<AtomicI32>)>,
        force_keyframe:Arc<AtomicBool>,recorder:Option<Arc<SessionRecorder>>,
        authority:Option<Arc<FrameAuthority>>,
        roi:Option<Arc<RoiAuthority>>,
    )->Result<Self,String>{
        if width<16||height<16||!rtc.configure_video(width,height){return Err("mf_video_config".into());}
        let stop_flag=Arc::new(AtomicBool::new(false));
        let frames_pushed=Arc::new(AtomicU64::new(0));
        let keyframes_pushed=Arc::new(AtomicU64::new(0));
        let pli_requests=Arc::new(AtomicU64::new(0));
        let fence=FrameFence::new();
        let last_frame=Arc::new(Mutex::new(None));
        let failure=Arc::new(Mutex::new(None::<String>));
        let stop=stop_flag.clone();let fp=frames_pushed.clone();let kp=keyframes_pushed.clone();
        let pr=pli_requests.clone();let fence_cap=fence.clone();let last=last_frame.clone();let failed=failure.clone();
        let hwnd_addr=target_hwnd.map(|h|h as usize);
        let (init_send,init_recv)=std::sync::mpsc::sync_channel::<Result<(),String>>(1);
        let t_cap=thread::spawn(move||{
            // COM, MFT and GDI stay on their owning thread. No executable is launched.
            let base_bps=opendive_mf_h264_review::Encoder::default_bitrate(width as usize,height as usize,fps) as u64;
            let mut codec_bps=base_bps;rtc.set_native_video_codec_rate(codec_bps);
            let mut enc=match opendive_mf_h264_review::Encoder::new_with_bitrate(width as usize,height as usize,fps,codec_bps as u32){
                Ok(v)=>v,Err(e)=>{let _=init_send.send(Err(format!("mf_encoder_init:{e}")));return;}
            };
            let mut capturer=match Capturer::new(src_origin_x,src_origin_y,src_w,src_h,width,height,hwnd_addr.map(|h|h as win32::HWND)){
                Ok(v)=>v,Err(_)=>{let _=init_send.send(Err("mf_capturer_init".into()));return;}
            };
            if init_send.send(Ok(())).is_err(){return;}
            let period=Duration::from_secs_f64(1.0/fps.max(1) as f64);
            if let Some((ordinary,key,metadata))=rtc.native_inspect_timing_bounds(){fence_cap.configure_native_timing(period,ordinary,key,metadata);}
            let mut first=true;let mut recover=true;let mut seq=0u64;
            // At most one native RTP AU in flight. Capturer keeps its own 8fps
            // tick even during network pacing. No unbounded encoded-frame queue.
            struct Pending{source_snapshot:(i32,i32,i32,i32),job:opendive_rust_media_transport::compat_rtc::VideoPending,seq:u64,wall:i64,ts:Instant,raw:Arc<Vec<u8>>,cursor:Option<(i32,i32)>,view:Option<CaptureView>,ticket:Option<Request>,roi_raw:Option<Vec<u8>>,hdr:Vec<u8>,body:Vec<u8>,key:bool}
            let mut stats_since=Instant::now();let mut last_seq=0u64;let mut delivered=0u64;let mut busy=0u64;let mut latency_ms=0u64;
            let mut pending:Option<Pending>=None;let mut last_reconfig=Instant::now();
            let mut source=(src_origin_x,src_origin_y,src_w,src_h);
            while !stop.load(Ordering::Acquire){
                let tick=Instant::now();
                if stats_since.elapsed().as_secs()>=6{
                    let dt=stats_since.elapsed().as_secs_f64();
                    logx::info("VIDEO",&format!("target_fps={} capture_fps={:.2} sent_fps={:.2} encoder_busy_skips={} capture_to_rtp_ms={}",fps,(seq-last_seq) as f64/dt,delivered as f64/dt,busy,latency_ms/delivered.max(1)));
                    stats_since=tick;last_seq=seq;delivered=0;busy=0;latency_ms=0;
                }
                if let Some(done)=pending.as_ref().and_then(|p|p.job.try_result()){
                    let p=pending.take().unwrap();fence_cap.clear_native_flight(p.seq);let scope_changed=p.source_snapshot!=source;
                    match done{
                     Ok(receipt)=>{
                      // The sender worker recorded the exact actual final RTP API completion;
                      // do not label later capture-poll time as the original push.
                      let push=receipt.completed_at;delivered+=1;latency_ms+=push.saturating_duration_since(p.ts).as_millis() as u64;
                      let frame_seq=fence_cap.notify_pushed_frame(p.seq,p.wall,p.ts,push,Some(p.raw.clone()),width as usize,height as usize,p.cursor);
                      let mut roi_ref=None;let mut dpi=0;
                      if let (Some(a),Some(v))=(&authority,p.view){dpi=v.scope.dpi();if receipt.packets>0{roi_ref=a.record_pushed(v,p.raw,p.cursor,frame_seq,receipt.rtp_timestamp,p.ts,push,p.wall);}}
                      if let (Some(a),Some(q))=(&roi,p.ticket){if let (Some(f),Some(pixels))=(roi_ref,p.roi_raw){a.complete(q,f,p.seq,dpi,pixels)}else{a.capture_failed(q,"roi_native_capture_or_push_unavailable")}}
                      if let Some(ref rec)=recorder{rec.record_video_au(&p.hdr,&p.body,width,height,p.key,false);}
                      if fp.fetch_add(1,Ordering::Relaxed)==0{logx::info("VIDEO","MF first RTP write confirmed");}
                      if p.key{kp.fetch_add(1,Ordering::Relaxed);}
                      recover=scope_changed;
                     }
                     Err(_)=>{if let (Some(a),Some(q))=(&roi,p.ticket){a.capture_failed(q,"roi_rtp_push_failed");}recover=true;}
                    }
                }
                // Reopen MFT only on a bounded rate-level transition; old
                // encoder is retained if the supported constructor fails.
                let requested=(base_bps.saturating_mul(rtc.native_video_rate_percent())/100).max(250_000).min(base_bps);
                if pending.is_none()&&requested!=codec_bps&&last_reconfig.elapsed()>=Duration::from_secs(2){
                    last_reconfig=Instant::now();
                    if let Ok(e)=opendive_mf_h264_review::Encoder::new_with_bitrate(width as usize,height as usize,fps,requested as u32){
                      enc=e;codec_bps=requested;rtc.set_native_video_codec_rate(codec_bps);recover=true;logx::info("VIDEO",&format!("Adaptive native codec target_bps={}",codec_bps));
                    }else{logx::warn("VIDEO","Adaptive encoder rate change rejected; previous encoder retained");}
                }
                if let Some(a)=&roi{a.expire_pending();}
                let mut before=None;
                if let Some(ref auth)=authority{
                    let Some(scope)=auth.scope()else{fence_cap.wait_next_tick(period);continue};
                    let next=scope.geometry.source();
                    if next!=source{
                        match Capturer::new(next.0,next.1,next.2,next.3,width,height,hwnd_addr.map(|h|h as win32::HWND)){
                            Ok(c)=>{capturer=c;source=next;recover=true},Err(_)=>{fence_cap.wait_next_tick(period);continue}
                        }
                    }
                    before=auth.capture_view();
                }
                let mut ticket=if pending.is_none(){roi.as_ref().zip(before.as_ref()).and_then(|(a,b)|a.take_for_capture(&b.scope.geometry))}else{None};
                // Capture timestamp is from this raw bitmap, not a later frame or inferred RTP offset.
                let ts=Instant::now();let wall=now_ntp_ms();
                let cxy=cursor_xy.as_ref().map(|(x,y)|(x.load(Ordering::Relaxed),y.load(Ordering::Relaxed)));
                match capturer.grab_bgr24_with_roi(cxy,ticket.as_ref().map(|q|q.region)){
                    Ok((bgr,cap_cursor,roi_raw))=>{
                        if stop.load(Ordering::Acquire){break;}
                        if first{first=false;logx::info("VIDEO","MF first live frame captured");}
                        let view=authority.as_ref().and_then(|a|a.capture_view()).filter(|after|before.as_ref()==Some(after)&&after.scope.geometry.source()==source);
                        // Explicitly selected window must still have the same identity at capture completion.
                        // Do not send a possibly substituted HWND's pixels, even as ordinary context.
                        if view.is_none(){if let (Some(a),Some(q))=(&roi,ticket.take()){a.capture_failed(q,"roi_capture_scope_changed");}}
                        if authority.is_some()&&hwnd_addr.is_some()&&view.is_none(){fence_cap.wait_next_tick(period);continue}
                        let raw=Arc::new(bgr.to_vec());if let Ok(mut g)=last.lock(){*g=Some(raw.clone());}
                        if let (Some(a),Some(v))=(&authority,&view){a.record_local(v.clone(),raw.clone(),cap_cursor,ts);}
                        seq+=1;
                        // A synchronous MFT emits exactly one AU per input; no duplicate or stale IDR.
                        let _=fence_cap.notify_captured_frame(seq,wall,ts,raw.clone(),width as usize,height as usize,cap_cursor);
                        // While a preceding AU is in flight, this newly captured bitmap remains
                        // available locally but is not encoded against an unconfirmed reference.
                        if pending.is_some(){busy+=1;if let (Some(a),Some(q))=(&roi,ticket.take()){a.capture_failed(q,"roi_pending_video");}let elapsed=tick.elapsed();if elapsed<period{fence_cap.wait_next_tick(period-elapsed);}continue}
                        let pli=rtc.take_keyframe_request();if pli{pr.fetch_add(1,Ordering::Relaxed);}
                        let force=force_keyframe.swap(false,Ordering::AcqRel)||pli||recover;
                        let au=match enc.encode(bgr,force){
                            Ok(v)=>v,Err(e)=>{if let Ok(mut g)=failed.lock(){*g=Some(format!("mf_encode:{e}"));}break;}
                        };
                        let (hdr,body,key)=split_sps_pps_and_slice(&au.annexb);
                        if body.is_empty()||key!=au.key||(key&&hdr.is_empty()){
                            if let Ok(mut g)=failed.lock(){*g=Some("mf_au_contract".into());}break;
                        }
                        if let Some(job)=rtc.submit_native_video(&hdr,&body,width,height,key,ts){
                            fence_cap.note_native_flight(seq,job.receipt_deadline());pending=Some(Pending{source_snapshot:source,job,seq,wall,ts,raw,cursor:cap_cursor,view,ticket:ticket.take(),roi_raw,hdr,body,key});
                        }else{
                            if let (Some(a),Some(q))=(&roi,ticket.take()){a.capture_failed(q,"roi_rtp_push_failed");}
                            recover=true;
                        }
                    },
                    Err(_)=>{if let (Some(a),Some(q))=(&roi,ticket.take()){a.capture_failed(q,"roi_capture_failed");}
                        logx::warn("VIDEO","MF capture frame rejected; no stale transmission");}
                }
                let elapsed=tick.elapsed();if elapsed<period{fence_cap.wait_next_tick(period-elapsed);}
            }
        });
        match init_recv.recv_timeout(Duration::from_secs(5)){
            Ok(Ok(()))=>{},
            Ok(Err(e))=>{let _=t_cap.join();return Err(e);},
            Err(_)=>{stop_flag.store(true,Ordering::Release);fence.notify_stop();return Err("mf_worker_init_timeout".into());}
        }
        logx::info("VIDEO","MF in-process H264 capture initialized");
        Ok(Self{stop_flag,child:Arc::new(Mutex::new(None)),t_cap:Some(t_cap),t_read:None,frames_pushed,keyframes_pushed,pli_requests,fence,last_frame,failure,width,height})
    }
    pub fn failure(&self)->Option<String>{self.failure.lock().ok().and_then(|v|v.clone())}

    pub fn save_last_frame_png(&self, path: &str) -> Result<(), String> {
        let data = self
            .last_frame
            .lock()
            .map_err(|_| "lock poisoned".to_string())?
            .clone()
            .ok_or_else(|| "no captured frame yet".to_string())?;
        save_bgr24_png_uncompressed(path, &data, self.width as usize, self.height as usize)
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.fence.notify_stop();
        if let Ok(mut g) = self.child.lock() {
            if let Some(mut c) = g.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        if let Some(t) = self.t_cap.take() {
            let _ = t.join();
        }
        if let Some(t) = self.t_read.take() {
            let _ = t.join();
        }
    }
}

impl Drop for CapturePipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Save an RGBA/BGRA top-down image buffer (premultiplied or straight alpha) composited over a solid RGB background.
pub fn save_bgra_composited_png(
    path: &str,
    bgra_u32: &[u32],
    w: usize,
    h: usize,
    bg_rgb: (u8, u8, u8),
) -> Result<(), String> {
    let stride = (w * 3).div_ceil(4) * 4;
    let mut bgr = vec![0u8; stride * h];
    for y in 0..h {
        for x in 0..w {
            let px = bgra_u32[y * w + x];
            let a = ((px >> 24) & 0xFF) as f32 / 255.0;
            let r = ((px >> 16) & 0xFF) as f32;
            let g = ((px >> 8) & 0xFF) as f32;
            let b = (px & 0xFF) as f32;
            // Input is premultiplied ARGB (0xAARRGGBB)
            let inv = 1.0 - a;
            let out_r = (r + bg_rgb.0 as f32 * inv).clamp(0.0, 255.0) as u8;
            let out_g = (g + bg_rgb.1 as f32 * inv).clamp(0.0, 255.0) as u8;
            let out_b = (b + bg_rgb.2 as f32 * inv).clamp(0.0, 255.0) as u8;
            let off = y * stride + x * 3;
            bgr[off] = out_b;
            bgr[off + 1] = out_g;
            bgr[off + 2] = out_r;
        }
    }
    save_bgr24_png_uncompressed(path, &bgr, w, h)
}

/// Reusable Win32 GDI single-frame capturer for HTTP / custom LoRA closed-loop control.
pub struct SingleFrameCapturer {
    inner: Capturer,
}

unsafe impl Send for SingleFrameCapturer {}

impl SingleFrameCapturer {
    pub fn new(
        src_origin_x: i32,
        src_origin_y: i32,
        src_w: i32,
        src_h: i32,
        dst_w: i32,
        dst_h: i32,
        target_hwnd: Option<win32::HWND>,
    ) -> Result<Self, String> {
        Ok(Self {
            inner: Capturer::new(
                src_origin_x,
                src_origin_y,
                src_w,
                src_h,
                dst_w,
                dst_h,
                target_hwnd,
            )?,
        })
    }

    pub fn grab_bgr24_copy(
        &mut self,
        cursor_override: Option<(i32, i32)>,
    ) -> Result<Vec<u8>, String> {
        Ok(self.inner.grab_bgr24(cursor_override)?.0.to_vec())
    }
}

/// Encode a BGR24 frame as compact JPEG via `ffmpeg` (fast ~70 KB upload), falling back to zero-dep PNG.
pub fn encode_bgr24_jpeg_or_png(bgr: &[u8], w: usize, h: usize) -> (&'static str, Vec<u8>) {
    if let Ok(ffmpeg) = find_ffmpeg() {
        let size_arg = format!("{}x{}", w, h);
        if let Ok(mut child) = Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgr24",
                "-s:v",
                &size_arg,
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "mjpeg",
                "-q:v",
                "4",
                "pipe:1",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(bgr);
                let _ = stdin.flush();
            }
            if let Ok(out) = child.wait_with_output() {
                if out.status.success() && out.stdout.len() > 256 {
                    return ("image/jpeg", out.stdout);
                }
            }
        }
    }
    ("image/png", encode_bgr24_png_uncompressed(bgr, w, h))
}

pub fn save_bgr24_png_file(path: &str, bgr: &[u8], w: usize, h: usize) -> Result<(), String> {
    save_bgr24_png_uncompressed(path, bgr, w, h)
}

/// Zero-dependency PNG encoder (uncompressed zlib stored blocks, instant & exact).
pub fn encode_bgr24_png_uncompressed(bgr: &[u8], w: usize, h: usize) -> Vec<u8> {
    let stride = (w * 3).div_ceil(4) * 4;
    let mut raw = Vec::with_capacity(h * (1 + w * 3));
    for y in 0..h {
        raw.push(0); // filter type 0
        let row = &bgr[y * stride..y * stride + w * 3];
        for px in row.chunks_exact(3) {
            raw.push(px[2]); // R
            raw.push(px[1]); // G
            raw.push(px[0]); // B
        }
    }

    // Wrap raw in zlib stream using stored deflate blocks (max 65535 bytes each)
    let mut zlib = Vec::with_capacity(raw.len() + raw.len() / 1000 + 64);
    zlib.push(0x78); // CMF
    zlib.push(0x01); // FLG (check bits OK)
    let mut pos = 0;
    while pos < raw.len() {
        let end = (pos + 65535).min(raw.len());
        let is_final = if end == raw.len() { 1u8 } else { 0u8 };
        let len = (end - pos) as u16;
        zlib.push(is_final);
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..end]);
        pos = end;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

/// Zero-dependency PNG writer (uncompressed zlib stored blocks, instant & exact).
fn save_bgr24_png_uncompressed(path: &str, bgr: &[u8], w: usize, h: usize) -> Result<(), String> {
    let png = encode_bgr24_png_uncompressed(bgr, w, h);
    std::fs::write(path, png).map_err(|e| format!("Failed writing PNG {}: {}", path, e))
}

fn write_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &b in tag.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_idr_and_pframe() {
        let au = [
            0, 0, 0, 1, 0x67, 1, 2, 3, // SPS
            0, 0, 0, 1, 0x68, 4, 5, // PPS
            0, 0, 0, 1, 0x65, 9, 9, 9, // IDR
        ];
        let (hdr, body, is_idr) = split_sps_pps_and_slice(&au);
        assert!(is_idr);
        assert_eq!(hdr.len(), 15);
        assert_eq!(body.len(), 8);

        let p = [0, 0, 0, 1, 0x41, 7, 8, 9];
        let (hdr2, body2, is_idr2) = split_sps_pps_and_slice(&p);
        assert!(!is_idr2);
        assert!(hdr2.is_empty());
        assert_eq!(body2.len(), 8);
    }

    fn paint_cursor_patch(buf: &mut [u8], w: usize, h: usize, cx: i32, cy: i32) {
        let stride = w * 3;
        for dy in -28..=28 {
            for dx in -28..=28 {
                let xx = cx + dx;
                let yy = cy + dy;
                if xx >= 0 && (xx as usize) < w && yy >= 0 && (yy as usize) < h {
                    let off = yy as usize * stride + xx as usize * 3;
                    buf[off] = 40;
                    buf[off + 1] = 235;
                    buf[off + 2] = 255;
                }
            }
        }
    }

    #[test]
    fn test_tile_and_screen_mad_cursor_only_vs_local_tile_vs_static() {
        let (w, h) = (1280usize, 720usize);
        let base_bg = vec![30u8; w * h * 3];

        // 1. Completely identical uncompressed BGR24 frames (e.g. 1024 dead wall): strictly 0.0 / 0.0!
        let (s_zero, t_zero) = compute_bgr24_screen_and_tile_mad(
            &base_bg,
            &base_bg,
            w,
            h,
            &[Some((640, 324)), Some((640, 324))],
        );
        assert_eq!(s_zero, 0.0);
        assert_eq!(t_zero, 0.0);

        // 2. Pure cursor movement from (220, 190) -> (980, 540): both ±28px boxes masked -> strictly 0.0 / 0.0!
        let mut f_before = base_bg.clone();
        let mut f_after = base_bg.clone();
        paint_cursor_patch(&mut f_before, w, h, 220, 190);
        paint_cursor_patch(&mut f_after, w, h, 980, 540);
        let (s_cur, t_cur) = compute_bgr24_screen_and_tile_mad(
            &f_before,
            &f_after,
            w,
            h,
            &[Some((220, 190)), Some((980, 540))],
        );
        assert_eq!(s_cur, 0.0);
        assert_eq!(t_cur, 0.0);

        // 3. Single local tile change (e.g. right notification panel col=7, row=1: x in 1120..1280, y in 180..360)
        let mut f_popup = base_bg.clone();
        for y in 180..360 {
            for x in 1120..1280 {
                let off = (y * w + x) * 3;
                f_popup[off] = 70; // +40 diff across all 3 channels in 1 of 32 tiles
                f_popup[off + 1] = 70;
                f_popup[off + 2] = 70;
            }
        }
        let (s_pop, t_pop) = compute_bgr24_screen_and_tile_mad(
            &base_bg,
            &f_popup,
            w,
            h,
            &[Some((640, 360)), Some((640, 360))],
        );
        assert!(
            t_pop > 8.0 && (t_pop - 40.0).abs() < 0.05,
            "expected tile_max_mad ~40.0 (>8.0), got {}",
            t_pop
        );
        assert!(
            s_pop > 0.5 && s_pop < 2.5,
            "expected small global screen_mad ~1.25, got {}",
            s_pop
        );
    }

    #[test]
    fn test_frame_fence_monotonic_clock_and_report() {
        let fence = FrameFence::new();
        assert_eq!(fence.latest_push_seq(), 0);
        assert_eq!(fence.latest_push_rel_ms(), -1);

        let (w, h) = (320usize, 180usize);
        let t0 = Instant::now();
        let mut f1 = vec![10u8; w * h * 3];
        paint_cursor_patch(&mut f1, w, h, 50, 50);

        fence.notify_pushed_frame(1, 1000, t0, t0, Some(Arc::new(f1)), w, h, Some((50, 50)));
        assert_eq!(fence.latest_push_seq(), 1);
        assert_eq!(fence.latest_push_rel_ms(), 0);

        // Without snapshot_action_baseline -> -1.0
        let rep_no_base = fence.wait_after_settle_report(0, 0, Some((50, 50)));
        assert_eq!(rep_no_base.screen_mad, -1.0);
        assert_eq!(rep_no_base.tile_max_mad, -1.0);

        // Snapshot baseline at cursor (50, 50), then push frame 2 at t0 + 125ms with cursor moved to (200, 120)
        fence.snapshot_action_baseline(Some((50, 50)));
        let fence_bg = fence.clone();
        let mover = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            let cap_t = Instant::now();
            let push_t = t0 + Duration::from_millis(125);
            let mut f2 = vec![10u8; w * h * 3];
            paint_cursor_patch(&mut f2, w, h, 200, 120);
            fence_bg.notify_pushed_frame(
                2,
                1125,
                cap_t,
                push_t,
                Some(Arc::new(f2)),
                w,
                h,
                Some((200, 120)),
            );
        });

        let rep = fence.wait_after_settle_report(5, 200, Some((200, 120)));
        mover.join().unwrap();
        assert!(!rep.timed_out);
        assert_eq!(rep.fence_seq, 2);
        assert_eq!(rep.fence_rel_ms, 125);
        assert_eq!(rep.screen_mad, 0.0);
        assert_eq!(rep.tile_max_mad, 0.0);
    }
}

#[cfg(test)]
mod roi_private_native {
    use super::*;
    use crate::input::pointer_guard::WindowStamp;
    #[link(name="user32")]extern "system"{
        fn GetThreadDesktop(tid:u32)->win32::HANDLE;
        fn GetUserObjectInformationW(h:win32::HANDLE,index:i32,data:*mut std::ffi::c_void,len:u32,needed:*mut u32)->win32::BOOL;
    }
    fn private_name(h:win32::HANDLE)->Option<String>{
        if h.is_null(){return None}
        unsafe{
            let mut name=[0u16;260];let mut n=0u32;let mut io=-1i32;
            if GetUserObjectInformationW(h,2,name.as_mut_ptr().cast(),(name.len()*2) as u32,&mut n)==0||
               GetUserObjectInformationW(h,6,(&mut io as *mut i32).cast(),4,&mut n)==0||io!=0{return None}
            Some(String::from_utf16_lossy(&name[..name.iter().position(|x|*x==0)?]))
        }
    }
    fn pixel(b:&[u8],w:usize,x:usize,y:usize)->[u8;3]{
        let stride=(w*3).div_ceil(4)*4;let i=y*stride+x*3;[b[i],b[i+1],b[i+2]]
    }
    #[test]
    #[ignore = "only exact separately approved cap-one non-input synthetic desktop provider"]
    fn roi_native_private_source(){
        let n=std::env::var("OD_ROI_FIXTURE_NONCE").expect("nonce");
        assert!(n.len()==32&&n.bytes().all(|x|x.is_ascii_digit()||matches!(x,b'a'..=b'f')));
        let h:usize=std::env::var("OD_ROI_FIXTURE_ROOT").unwrap().parse().unwrap();
        let pid:u32=std::env::var("OD_ROI_FIXTURE_PID").unwrap().parse().unwrap();
        let tid:u32=std::env::var("OD_ROI_FIXTURE_TID").unwrap().parse().unwrap();
        assert!(h>0&&pid>0&&tid>0);
        let hwnd=h as win32::HWND;
        let expected_desktop=format!("OpenDiveDev_{n}");
        // Refuse capture before proving both actual non-input desktop identities and exact synthetic root.
        unsafe{
            assert_eq!(private_name(GetThreadDesktop(win32::GetCurrentThreadId())).as_deref(),Some(expected_desktop.as_str()));
            assert_eq!(private_name(GetThreadDesktop(tid)).as_deref(),Some(expected_desktop.as_str()));
            let mut actual_pid=0;
            assert_eq!(win32::GetWindowThreadProcessId(hwnd,&mut actual_pid),tid);assert_eq!(actual_pid,pid);
            assert_eq!(win32::GetAncestor(hwnd,win32::GA_ROOT),hwnd);
            let mut title=[0u16;256];let mut class=[0u16;256];
            let a=win32::GetWindowTextW(hwnd,title.as_mut_ptr(),title.len() as i32);
            let b=win32::GetClassNameW(hwnd,class.as_mut_ptr(),class.len() as i32);
            assert!(a>0&&b>0);assert_eq!(String::from_utf16_lossy(&title[..a as usize]),format!("OpenDiveRoiProbe_{n}"));
            assert_eq!(String::from_utf16_lossy(&class[..b as usize]),format!("OpenDiveRoiClass_{n}"));
        }
        win32::enable_dpi_awareness();
        assert!(crate::media::source_roi::physical_pixels_aware(),"actual per-monitor DPI awareness");
        let stamp=WindowStamp::sample(hwnd).expect("exact visible synthetic root");
        assert_eq!(stamp.pid,pid);assert_eq!(stamp.tid,tid);assert_eq!(stamp.rect,[20,30,1017,643]);assert!(stamp.dpi>0);
        let mut cap=Capturer::new(20,30,997,613,640,360,Some(hwnd)).expect("native fixture GDI setup");
        let mut elapsed=Vec::new();
        // 1: clipped-at-source-boundary test, not logical/DPI-virtualized pixels.
        let t=Instant::now();
        let (ordinary,_,raw)=cap.grab_bgr24_with_roi(Some((-1,-1)),Some(Region{x:0,y:0,width:9,height:11})).unwrap();
        let raw=raw.expect("actual top-left crop");
        assert_eq!(ordinary.len(),640*360*3);assert_eq!(raw.len(),28*11);
        assert_eq!(pixel(&raw,9,1,1),[16,240,0]);assert_eq!(pixel(&raw,9,8,10),[16,12,8]);
        elapsed.push(t.elapsed().as_micros());
        // 2: dynamic four-pixel token and scaled frame's separate large token must have identical
        // real color from ONE native PrintWindow snapshot, even at non-integral source/frame ratios.
        let t=Instant::now();
        let (ordinary,_,raw)=cap.grab_bgr24_with_roi(Some((-1,-1)),Some(Region{x:494,y:301,width:13,height:11})).unwrap();
        let raw=raw.expect("actual small control crop");
        let token=pixel(&raw,13,5,5);
        assert!(token==[32,64,240]||token==[240,96,16]);
        assert_eq!(token,pixel(ordinary,640,77,70),"same source-snapshot token");
        assert_eq!(pixel(&raw,13,0,0),[16,12,8]);
        elapsed.push(t.elapsed().as_micros());
        // 3: exact positive edge, odd width and padded source stride.
        let t=Instant::now();
        let (_,_,raw)=cap.grab_bgr24_with_roi(Some((-1,-1)),Some(Region{x:988,y:604,width:9,height:9})).unwrap();
        let raw=raw.expect("actual bottom-right crop");
        assert_eq!(pixel(&raw,9,8,8),[20,170,200]);assert_eq!(pixel(&raw,9,0,0),[16,12,8]);
        elapsed.push(t.elapsed().as_micros());
        assert!(cap.native_snapshot(Region{x:996,y:612,width:2,height:2}).is_err());
        assert_eq!(WindowStamp::sample(hwnd),Some(stamp.clone()),"provider identity unchanged");
        drop(cap);
        println!("ROI_NATIVE_RECEIPT {}",serde_json::json!({"actual_native_crops":3,"same_snapshot_color":true,"bounds_rejected":true,"actual_dpi":stamp.dpi,"source":[997,613],"ordinary_frame":[640,360],"origin":[20,30],"capture_us":elapsed,"noninput":true}));
    }
}

#[cfg(test)]
mod post_inspect_wait_tests{
 use super::*;
 fn push(f:&FrameFence,seq:u64,cap:Instant){f.notify_pushed_frame(seq,now_ntp_ms(),cap,Instant::now(),Some(Arc::new(vec![0;12])),2,2,None);}
 #[test]fn post_inspect_waits_actual_new_capture_past_legacy_220(){
  let f=FrameFence::new();f.configure_native_timing(Duration::from_millis(125),Duration::from_millis(700),Duration::from_millis(1600),Duration::from_millis(600));
  let stale=Instant::now()-Duration::from_millis(50);push(&f,1,stale);
  let w=f.begin_inspect_window(5,220,||false).unwrap();let g=f.clone();
  let th=thread::spawn(move||{thread::sleep(Duration::from_millis(60));push(&g,2,stale);thread::sleep(Duration::from_millis(370));push(&g,3,Instant::now());});
  let r=f.wait_inspect_frame(&w,w.seq0,None,||false);th.join().unwrap();
  assert!(!r.timed_out&&r.capture_seq==3&&r.fence_seq==3);assert!(w.budget>Duration::from_millis(220));
 }
 #[test]fn post_inspect_pending_resource_budget_and_cancel_bound(){
  let f=FrameFence::new();f.configure_native_timing(Duration::from_millis(125),Duration::from_millis(700),Duration::from_millis(1600),Duration::from_millis(600));
  let base=f.begin_inspect_window(0,220,||false).unwrap();f.note_native_flight(4,Instant::now()+Duration::from_millis(1000));
  let w=f.begin_inspect_window(0,220,||false).unwrap();assert!(w.budget>base.budget+Duration::from_millis(800));assert!(w.budget<Duration::from_millis(4200));
  let stop=Arc::new(AtomicBool::new(false));let q=stop.clone();let th=thread::spawn(move||{thread::sleep(Duration::from_millis(80));q.store(true,Ordering::Release);});
  let t=Instant::now();let r=f.wait_inspect_frame(&w,w.seq0,None,||stop.load(Ordering::Acquire));th.join().unwrap();
  assert!(r.timed_out&&r.fence_seq==0&&t.elapsed()<Duration::from_millis(500));
 }
}
