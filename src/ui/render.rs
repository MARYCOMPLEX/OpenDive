//! Pure-Rust 2D SDF premultiplied ARGB rasterizer, vector icons, and GDI luminance text blender.
//! Avoids all GDI+ COM ABI quirks on `x86_64-pc-windows-gnu` and guarantees crisp alpha on layered windows.

use crate::platform::win32;
use std::ptr;

#[inline]
pub fn dist(ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    ((ax - bx) * (ax - bx) + (ay - by) * (ay - by)).sqrt()
}

#[inline]
pub fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let mx = qx.max(0.0);
    let my = qy.max(0.0);
    (mx * mx + my * my).sqrt() + qx.max(qy).min(0.0) - r
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay).max(1e-6)).clamp(0.0, 1.0);
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

#[inline]
fn blend_over(dst: u32, r: u8, g: u8, b: u8, a: f32) -> u32 {
    if a <= 0.001 {
        return dst;
    }
    let sa = a.clamp(0.0, 1.0);
    let inv = 1.0 - sa;
    let da = ((dst >> 24) & 0xFF) as f32 / 255.0;
    let dr = ((dst >> 16) & 0xFF) as f32;
    let dg = ((dst >> 8) & 0xFF) as f32;
    let db = (dst & 0xFF) as f32;

    let oa = (sa + da * inv).clamp(0.0, 1.0);
    let or = (r as f32 * sa + dr * inv).clamp(0.0, 255.0) as u32;
    let og = (g as f32 * sa + dg * inv).clamp(0.0, 255.0) as u32;
    let ob = (b as f32 * sa + db * inv).clamp(0.0, 255.0) as u32;
    let oai = (oa * 255.0).round() as u32;
    (oai << 24) | (or << 16) | (og << 8) | ob
}

#[allow(clippy::too_many_arguments)]
pub fn draw_shadow_pill(
    buf: &mut [u32],
    w: usize,
    h: usize,
    x: f32,
    y: f32,
    pw: f32,
    ph: f32,
    r: f32,
    dy_off: f32,
    blur: f32,
    max_alpha: f32,
) {
    let cx = x + pw * 0.5;
    let cy = y + ph * 0.5 + dy_off;
    let bx = pw * 0.5;
    let by = ph * 0.5;
    let x0 = (x - blur).floor().max(0.0) as usize;
    let y0 = (y + dy_off - blur).floor().max(0.0) as usize;
    let x1 = (x + pw + blur).ceil().min(w as f32) as usize;
    let y1 = (y + ph + dy_off + blur).ceil().min(h as f32) as usize;

    for yy in y0..y1 {
        let py = yy as f32 + 0.5 - cy;
        for xx in x0..x1 {
            let px = xx as f32 + 0.5 - cx;
            let d = sd_rounded_box(px, py, bx, by, r);
            if d < blur {
                let t = (1.0 - (d / blur).max(0.0)).clamp(0.0, 1.0);
                let a = t * t * max_alpha;
                let idx = yy * w + xx;
                buf[idx] = blend_over(buf[idx], 15, 23, 42, a);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_fill_stroke_pill(
    buf: &mut [u32],
    w: usize,
    h: usize,
    x: f32,
    y: f32,
    pw: f32,
    ph: f32,
    r: f32,
    fill: (u8, u8, u8),
    stroke: (u8, u8, u8),
    stroke_w: f32,
) {
    let cx = x + pw * 0.5;
    let cy = y + ph * 0.5;
    let bx = pw * 0.5;
    let by = ph * 0.5;
    let x0 = (x - stroke_w - 2.0).floor().max(0.0) as usize;
    let y0 = (y - stroke_w - 2.0).floor().max(0.0) as usize;
    let x1 = (x + pw + stroke_w + 2.0).ceil().min(w as f32) as usize;
    let y1 = (y + ph + stroke_w + 2.0).ceil().min(h as f32) as usize;

    for yy in y0..y1 {
        let py = yy as f32 + 0.5 - cy;
        for xx in x0..x1 {
            let px = xx as f32 + 0.5 - cx;
            let d = sd_rounded_box(px, py, bx, by, r);
            let outer_a = (0.5 - d).clamp(0.0, 1.0);
            if outer_a <= 0.001 {
                continue;
            }
            let idx = yy * w + xx;
            if stroke_w > 0.01 {
                let inner_d = d + stroke_w;
                let fill_a = (0.5 - inner_d).clamp(0.0, 1.0);
                let px_after = blend_over(buf[idx], stroke.0, stroke.1, stroke.2, outer_a);
                buf[idx] = blend_over(px_after, fill.0, fill.1, fill.2, fill_a);
            } else {
                buf[idx] = blend_over(buf[idx], fill.0, fill.1, fill.2, outer_a);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_circle_aa(
    buf: &mut [u32],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    r: f32,
    cr: u8,
    cg: u8,
    cb: u8,
    alpha: f32,
) {
    let x0 = (cx - r - 2.0).floor().max(0.0) as usize;
    let y0 = (cy - r - 2.0).floor().max(0.0) as usize;
    let x1 = (cx + r + 2.0).ceil().min(w as f32) as usize;
    let y1 = (cy + r + 2.0).ceil().min(h as f32) as usize;
    for yy in y0..y1 {
        let dy = yy as f32 + 0.5 - cy;
        for xx in x0..x1 {
            let dx = xx as f32 + 0.5 - cx;
            let d = (dx * dx + dy * dy).sqrt() - r;
            let cov = (0.5 - d).clamp(0.0, 1.0) * alpha;
            if cov > 0.001 {
                let idx = yy * w + xx;
                buf[idx] = blend_over(buf[idx], cr, cg, cb, cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_rect_aa(
    buf: &mut [u32],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    half_w: f32,
    half_h: f32,
    r: f32,
    cr: u8,
    cg: u8,
    cb: u8,
    alpha: f32,
) {
    let x0 = (cx - half_w - 2.0).floor().max(0.0) as usize;
    let y0 = (cy - half_h - 2.0).floor().max(0.0) as usize;
    let x1 = (cx + half_w + 2.0).ceil().min(w as f32) as usize;
    let y1 = (cy + half_h + 2.0).ceil().min(h as f32) as usize;
    for yy in y0..y1 {
        let py = yy as f32 + 0.5 - cy;
        for xx in x0..x1 {
            let px = xx as f32 + 0.5 - cx;
            let d = sd_rounded_box(px, py, half_w, half_h, r);
            let cov = (0.5 - d).clamp(0.0, 1.0) * alpha;
            if cov > 0.001 {
                let idx = yy * w + xx;
                buf[idx] = blend_over(buf[idx], cr, cg, cb, cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_segment_aa(
    buf: &mut [u32],
    w: usize,
    h: usize,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    thickness: f32,
    col: (u8, u8, u8),
) {
    let r = thickness * 0.5;
    let x0 = (ax.min(bx) - r - 2.0).floor().max(0.0) as usize;
    let y0 = (ay.min(by) - r - 2.0).floor().max(0.0) as usize;
    let x1 = (ax.max(bx) + r + 2.0).ceil().min(w as f32) as usize;
    let y1 = (ay.max(by) + r + 2.0).ceil().min(h as f32) as usize;
    for yy in y0..y1 {
        let py = yy as f32 + 0.5;
        for xx in x0..x1 {
            let px = xx as f32 + 0.5;
            let d = sd_segment(px, py, ax, ay, bx, by) - r;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.001 {
                let idx = yy * w + xx;
                buf[idx] = blend_over(buf[idx], col.0, col.1, col.2, cov);
            }
        }
    }
}

pub fn draw_play_triangle(
    buf: &mut [u32],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    size: f32,
    col: (u8, u8, u8),
) {
    let p0 = (cx - size * 0.55, cy - size * 0.85);
    let p1 = (cx - size * 0.55, cy + size * 0.85);
    let p2 = (cx + size * 0.85, cy);
    let x0 = (p0.0 - 2.0).floor().max(0.0) as usize;
    let y0 = (p0.1 - 2.0).floor().max(0.0) as usize;
    let x1 = (p2.0 + 2.0).ceil().min(w as f32) as usize;
    let y1 = (p1.1 + 2.0).ceil().min(h as f32) as usize;

    for yy in y0..y1 {
        let py = yy as f32 + 0.5;
        for xx in x0..x1 {
            let px = xx as f32 + 0.5;
            let d0 = sd_segment(px, py, p0.0, p0.1, p1.0, p1.1);
            let d1 = sd_segment(px, py, p1.0, p1.1, p2.0, p2.1);
            let d2 = sd_segment(px, py, p2.0, p2.1, p0.0, p0.1);
            let c0 = (p1.0 - p0.0) * (py - p0.1) - (p1.1 - p0.1) * (px - p0.0);
            let c1 = (p2.0 - p1.0) * (py - p1.1) - (p2.1 - p1.1) * (px - p1.0);
            let c2 = (p0.0 - p2.0) * (py - p2.1) - (p0.1 - p2.1) * (px - p2.0);
            let inside =
                (c0 <= 0.0 && c1 <= 0.0 && c2 <= 0.0) || (c0 >= 0.0 && c1 >= 0.0 && c2 >= 0.0);
            let sd = if inside {
                -d0.min(d1).min(d2)
            } else {
                d0.min(d1).min(d2)
            };
            let cov = (0.5 - (sd - 0.8)).clamp(0.0, 1.0);
            if cov > 0.001 {
                let idx = yy * w + xx;
                buf[idx] = blend_over(buf[idx], col.0, col.1, col.2, cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_mic_icon(
    buf: &mut [u32],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    col: (u8, u8, u8),
    muted: bool,
) {
    draw_rounded_rect_aa(
        buf,
        w,
        h,
        cx,
        cy - 2.0 * s,
        2.7 * s,
        4.8 * s,
        2.7 * s,
        col.0,
        col.1,
        col.2,
        1.0,
    );
    let r = 5.2 * s;
    let cy_arc = cy - 0.8 * s;
    let thick = 1.45 * s;
    let x0 = (cx - r - 2.0 * s).floor().max(0.0) as usize;
    let y0 = (cy_arc - 1.0 * s).floor().max(0.0) as usize;
    let x1 = (cx + r + 2.0 * s).ceil().min(w as f32) as usize;
    let y1 = (cy_arc + r + 2.0 * s).ceil().min(h as f32) as usize;
    for yy in y0..y1 {
        let dy = yy as f32 + 0.5 - cy_arc;
        if dy < 0.0 {
            continue;
        }
        for xx in x0..x1 {
            let dx = xx as f32 + 0.5 - cx;
            let d = ((dx * dx + dy * dy).sqrt() - r).abs() - thick * 0.5;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.001 {
                let idx = yy * w + xx;
                buf[idx] = blend_over(buf[idx], col.0, col.1, col.2, cov);
            }
        }
    }
    draw_segment_aa(buf, w, h, cx, cy + 4.4 * s, cx, cy + 7.2 * s, 1.45 * s, col);
    draw_segment_aa(
        buf,
        w,
        h,
        cx - 2.8 * s,
        cy + 7.2 * s,
        cx + 2.8 * s,
        cy + 7.2 * s,
        1.45 * s,
        col,
    );
    if muted {
        draw_segment_aa(
            buf,
            w,
            h,
            cx - 6.8 * s,
            cy - 6.8 * s,
            cx + 6.8 * s,
            cy + 6.8 * s,
            1.65 * s,
            (185, 65, 65),
        );
    }
}

pub fn draw_sliders_icon(
    buf: &mut [u32],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    s: f32,
    col: (u8, u8, u8),
) {
    let hw = 6.2 * s;
    let lw = 1.35 * s;
    let dy = 3.8 * s;
    // Three horizontal slider tracks with staggered knob dots
    draw_segment_aa(buf, w, h, cx - hw, cy - dy, cx + hw, cy - dy, lw, col);
    draw_circle_aa(
        buf,
        w,
        h,
        cx - 2.2 * s,
        cy - dy,
        1.9 * s,
        col.0,
        col.1,
        col.2,
        1.0,
    );

    draw_segment_aa(buf, w, h, cx - hw, cy, cx + hw, cy, lw, col);
    draw_circle_aa(
        buf,
        w,
        h,
        cx + 2.4 * s,
        cy,
        1.9 * s,
        col.0,
        col.1,
        col.2,
        1.0,
    );

    draw_segment_aa(buf, w, h, cx - hw, cy + dy, cx + hw, cy + dy, lw, col);
    draw_circle_aa(
        buf,
        w,
        h,
        cx - 1.2 * s,
        cy + dy,
        1.9 * s,
        col.0,
        col.1,
        col.2,
        1.0,
    );
}

pub fn draw_wifi_alert_icon(buf: &mut [u32], w: usize, h: usize, cx: f32, cy: f32, s: f32) {
    let base_y = cy + 5.8 * s;
    let col = (107, 114, 128);
    let radii = [3.6 * s, 6.8 * s, 10.0 * s];
    let thick = 1.45 * s;
    let max_r = 12.0 * s;
    let x0 = (cx - max_r).floor().max(0.0) as usize;
    let y0 = (base_y - max_r).floor().max(0.0) as usize;
    let x1 = (cx + max_r).ceil().min(w as f32) as usize;
    let y1 = (base_y + 3.0 * s).ceil().min(h as f32) as usize;

    for yy in y0..y1 {
        let dy = yy as f32 + 0.5 - base_y;
        for xx in x0..x1 {
            let dx = xx as f32 + 0.5 - cx;
            if dy > -0.5 * s || dx.abs() > (-dy) * 1.1 {
                continue;
            }
            if dx.abs() < 2.2 * s && dy < -2.6 * s {
                continue;
            }
            let rad = (dx * dx + dy * dy).sqrt();
            let mut min_d = 999.0f32;
            for &ar in &radii {
                min_d = min_d.min((rad - ar).abs());
            }
            let cov = (0.5 - (min_d - thick * 0.5)).clamp(0.0, 1.0);
            if cov > 0.001 {
                let idx = yy * w + xx;
                buf[idx] = blend_over(buf[idx], col.0, col.1, col.2, cov);
            }
        }
    }
    draw_segment_aa(
        buf,
        w,
        h,
        cx,
        base_y - 8.2 * s,
        cx,
        base_y - 3.6 * s,
        1.5 * s,
        (75, 85, 99),
    );
    draw_circle_aa(buf, w, h, cx, base_y - 0.8 * s, 1.1 * s, 75, 85, 99, 1.0);
}

#[allow(clippy::too_many_arguments)]
pub fn draw_spinner_arc(
    buf: &mut [u32],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    r: f32,
    thick: f32,
    angle: f32,
) {
    let x0 = (cx - r - 2.0).floor().max(0.0) as usize;
    let y0 = (cy - r - 2.0).floor().max(0.0) as usize;
    let x1 = (cx + r + 2.0).ceil().min(w as f32) as usize;
    let y1 = (cy + r + 2.0).ceil().min(h as f32) as usize;
    for yy in y0..y1 {
        let dy = yy as f32 + 0.5 - cy;
        for xx in x0..x1 {
            let dx = xx as f32 + 0.5 - cx;
            let rad = (dx * dx + dy * dy).sqrt();
            let d = (rad - r).abs() - thick * 0.5;
            let ring = (0.5 - d).clamp(0.0, 1.0);
            if ring <= 0.001 {
                continue;
            }
            let a = dy.atan2(dx) - angle;
            let norm = (a.rem_euclid(std::f32::consts::TAU)) / std::f32::consts::TAU;
            let idx = yy * w + xx;
            let mut px = blend_over(buf[idx], 219, 234, 254, ring);
            if norm < 0.38 {
                let fade = 1.0 - (norm / 0.38) * 0.25;
                px = blend_over(px, 29, 99, 184, ring * fade);
            }
            buf[idx] = px;
        }
    }
}

pub fn measure_text_width(font: win32::HFONT, text: &str) -> i32 {
    unsafe {
        let hdc_screen = win32::GetDC(ptr::null_mut());
        let hdc_mem = win32::CreateCompatibleDC(hdc_screen);
        let old = win32::SelectObject(hdc_mem, font);
        let mut r = win32::RECT::default();
        let wtext = win32::wide(text);
        win32::DrawTextW(
            hdc_mem,
            wtext.as_ptr(),
            -1,
            &mut r,
            win32::DT_CALCRECT | win32::DT_SINGLELINE | win32::DT_NOPREFIX,
        );
        win32::SelectObject(hdc_mem, old);
        win32::DeleteDC(hdc_mem);
        win32::ReleaseDC(ptr::null_mut(), hdc_screen);
        (r.right - r.left).max(0)
    }
}

/// Renders white text onto a black scratch DIBSection and composites it by luminance
/// onto the premultiplied ARGB canvas so GDI never zeroes out the layered alpha channel.
#[allow(clippy::too_many_arguments)]
pub fn blend_gdi_text(
    buf: &mut [u32],
    w: usize,
    h: usize,
    font: win32::HFONT,
    text: &str,
    rect: win32::RECT,
    fmt: win32::UINT,
    color: (u8, u8, u8),
) {
    let rw = (rect.right - rect.left).max(0) as usize;
    let rh = (rect.bottom - rect.top).max(0) as usize;
    if rw == 0 || rh == 0 || text.is_empty() {
        return;
    }
    unsafe {
        let hdc_screen = win32::GetDC(ptr::null_mut());
        let hdc_mem = win32::CreateCompatibleDC(hdc_screen);
        let mut bmi = win32::BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<win32::BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = rw as i32;
        bmi.bmiHeader.biHeight = -(rh as i32);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = win32::BI_RGB;

        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        let hbm = win32::CreateDIBSection(
            hdc_mem,
            &bmi,
            win32::DIB_RGB_COLORS,
            &mut bits,
            ptr::null_mut(),
            0,
        );
        if !hbm.is_null() && !bits.is_null() {
            ptr::write_bytes(bits as *mut u8, 0, rw * rh * 4);
            let old_bm = win32::SelectObject(hdc_mem, hbm);
            let old_fn = win32::SelectObject(hdc_mem, font);
            win32::SetBkMode(hdc_mem, win32::TRANSPARENT);
            win32::SetTextColor(hdc_mem, 0x00FF_FFFF);
            let mut local_r = win32::RECT {
                left: 0,
                top: 0,
                right: rw as i32,
                bottom: rh as i32,
            };
            let wtext = win32::wide(text);
            win32::DrawTextW(hdc_mem, wtext.as_ptr(), -1, &mut local_r, fmt);

            let mask = std::slice::from_raw_parts(bits as *const u32, rw * rh);
            for yy in 0..rh {
                let dy = rect.top + yy as i32;
                if dy < 0 || dy >= h as i32 {
                    continue;
                }
                for xx in 0..rw {
                    let dx = rect.left + xx as i32;
                    if dx < 0 || dx >= w as i32 {
                        continue;
                    }
                    let m = mask[yy * rw + xx];
                    let mr = (m >> 16) & 0xFF;
                    let mg = (m >> 8) & 0xFF;
                    let mb = m & 0xFF;
                    let cov = mr.max(mg).max(mb) as f32 / 255.0;
                    if cov > 0.01 {
                        let idx = dy as usize * w + dx as usize;
                        buf[idx] = blend_over(buf[idx], color.0, color.1, color.2, cov);
                    }
                }
            }
            win32::SelectObject(hdc_mem, old_fn);
            win32::SelectObject(hdc_mem, old_bm);
            win32::DeleteObject(hbm);
        }
        win32::DeleteDC(hdc_mem);
        win32::ReleaseDC(ptr::null_mut(), hdc_screen);
    }
}
