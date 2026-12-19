//! Windows virtual-key mapping and low-level `SendInput` / child-window hit helpers.

use crate::platform::win32;

pub fn send_inputs(items: &[win32::INPUT]) {
    unsafe {
        win32::SendInput(
            items.len() as win32::UINT,
            items.as_ptr(),
            std::mem::size_of::<win32::INPUT>() as i32,
        );
    }
}

pub fn hit_child(root: win32::HWND, sx: i32, sy: i32) -> (win32::HWND, i32, i32) {
    struct Ctx {
        sx: i32,
        sy: i32,
        best_area: i64,
        best: Option<(win32::HWND, i32, i32)>,
    }
    unsafe extern "system" fn cb(ch: win32::HWND, lp: win32::LPARAM) -> win32::BOOL {
        let ctx = &mut *(lp as *mut Ctx);
        let mut r = win32::RECT::default();
        if win32::GetWindowRect(ch, &mut r) != 0
            && ctx.sx >= r.left
            && ctx.sx < r.right
            && ctx.sy >= r.top
            && ctx.sy < r.bottom
        {
            let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
            if area < ctx.best_area {
                ctx.best_area = area;
                ctx.best = Some((ch, ctx.sx - r.left, ctx.sy - r.top));
            }
        }
        1
    }
    let mut ctx = Ctx {
        sx,
        sy,
        best_area: i64::MAX,
        best: None,
    };
    unsafe {
        win32::EnumChildWindows(root, Some(cb), (&mut ctx as *mut Ctx) as win32::LPARAM);
    }
    ctx.best.unwrap_or((root, sx, sy))
}

pub fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x6F | 0xA3 | 0xA5
    )
}

pub fn map_vk(key: &str) -> Option<u16> {
    let k = key.trim().to_ascii_lowercase();
    let named = match k.as_str() {
        "enter" | "return" => Some(0x0D),
        "tab" => Some(0x09),
        "escape" | "esc" => Some(0x1B),
        "backspace" | "bksp" => Some(0x08),
        "delete" | "del" => Some(0x2E),
        "insert" | "ins" => Some(0x2D),
        "space" | "spacebar" => Some(0x20),
        "left" | "arrowleft" => Some(0x25),
        "up" | "arrowup" => Some(0x26),
        "right" | "arrowright" => Some(0x27),
        "down" | "arrowdown" => Some(0x28),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "ctrl" | "control" => Some(0x11),
        "alt" | "option" | "menu" => Some(0x12),
        "shift" => Some(0x10),
        "win" | "super" | "meta" | "cmd" | "command" => Some(0x5B),
        "capslock" => Some(0x14),
        "printscreen" | "prtsc" => Some(0x2C),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    let mut chars = k.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let scan = unsafe { win32::VkKeyScanW(ch as u16) };
    if scan == -1 {
        None
    } else {
        Some((scan & 0xFF) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vk_mapping() {
        assert_eq!(map_vk("enter"), Some(0x0D));
        assert_eq!(map_vk("Ctrl"), Some(0x11));
        assert_eq!(map_vk("escape"), Some(0x1B));
        assert_eq!(map_vk("f5"), Some(0x74));
    }
}
